//! Stage 5.1 multi-framework Linux builders, `SafeOutputRoot` shim generator, `xcodebuild`
//! stand-in, and `Fastlane` / `Carthage` / `CocoaPods` runners.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use xdev_core::cli_ecosystem::PodsAction;
use xdev_core::ecosystem::{
    CarthageAction, DotnetIosBuildPlan, FlutterBuildPlan, KmpBuildPlan, RustIosBuildPlan,
    SwiftBuildPlan, XcodeBuildSettingsReport, XcodeListReport, XcodebuildAction, XcodebuildCommand,
    XcodebuildMode, check_bazel_rules_apple_unsupported, inspect_xcode_build_settings,
    inspect_xcode_list, plan_carthage, plan_cocoapods, plan_dotnet_ios_build_for_target,
    plan_fastlane, plan_flutter_build_for_target, plan_kmp_build_for_target,
    plan_rust_ios_build_for_target, plan_swift_build,
};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::fingerprint::{
    CachedBuildEntry, NativeBuildCache, compute_native_fingerprint, fingerprint_app_dir,
};
use xdev_core::macho::{RpathAuditReport, verify_app_rpath_dependencies};
use xdev_core::model::{BuildConfiguration, OutputFormat, ProjectKind, RunIosOptions};
use xdev_core::overlay::SafeOutputRoot;
use xdev_core::plist_util::encode_xml_plist;

use crate::build_cache::{BuildCacheSlot, lookup_build, wants_install};
use crate::build_common::{
    LinuxBuildTarget, SimInstallTarget, SimLaunchOutcome, cache_app_path, cache_matches_target,
    copy_app_bundle_to, default_fingerprint_context, ensure_build_nofile_limit,
    install_and_launch_app_in_context, install_and_launch_on_simulator, lock_build,
    prepare_simulator_app_bundle, prepend_swift_path, resolve_build_root, resolve_cache_base,
    run_xtool_build_for_triple_with_output, validate_app_name,
};
use crate::darwin_tools::{
    build_swift_tool_path_cached, prepare_darwin_platform_overlay_for_build,
};
use crate::passthrough::PassthroughInvocation;
use crate::toolchain::{EnvSnapshot, ToolchainProbe, child_stderr_stdio, executable, remedy};
use crate::xtool_install::XtoolInstallContext;
use crate::xtool_preflight::resolve_checked_build_target;

/// Discovered Stage 5.1 multi-framework and auxiliary CLI binaries from [`EnvSnapshot`].
///
/// Kept separate from [`ToolchainProbe`] so core toolchain JSON contracts stay backward-compatible.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct EcosystemToolProbe {
    /// Resolved `swbuild` or `swift-build` binary (`SwiftBuild`).
    pub swbuild: Option<PathBuf>,
    /// Resolved `flutter` binary (`Flutter`).
    pub flutter: Option<PathBuf>,
    /// Resolved `gradle` binary (`Kotlin` Multiplatform).
    pub gradle: Option<PathBuf>,
    /// JDK launchers from `JAVA_HOME` or the system path.
    pub java: Option<PathBuf>,
    /// Java compiler, absent in runtime-only installations.
    pub javac: Option<PathBuf>,
    /// Rust compiler.
    pub rustc: Option<PathBuf>,
    /// Rust target manager.
    pub rustup: Option<PathBuf>,
    /// Resolved `cargo` binary (`Rust` iOS).
    pub cargo: Option<PathBuf>,
    /// Resolved `dotnet` binary (`.NET` iOS).
    pub dotnet: Option<PathBuf>,
    /// Resolved `pod` binary (`CocoaPods`).
    pub pod: Option<PathBuf>,
    /// Resolved `carthage` binary (`Carthage`).
    pub carthage: Option<PathBuf>,
    /// Resolved `fastlane` binary (`Fastlane`).
    pub fastlane: Option<PathBuf>,
    /// Resolved Ruby `bundle` binary.
    pub bundle: Option<PathBuf>,
    /// Resolved `clang` binary for Darwin wrapper shims.
    pub clang: Option<PathBuf>,
    /// Resolved `llvm-ar` or `ar` archive tool.
    pub llvm_ar: Option<PathBuf>,
}

impl EcosystemToolProbe {
    /// Gradle needs a full JDK, not just a Java runtime.
    #[must_use]
    pub fn has_jdk(&self) -> bool {
        self.java.is_some() && self.javac.is_some()
    }
}

/// Isolated shim directory materialized strictly inside [`SafeOutputRoot`] under `.xdev/build/shims/`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GeneratedShimSet {
    /// Canonical directory containing generated executable shims.
    pub shim_dir: PathBuf,
    /// Paths of materialized shim scripts inside `shim_dir`.
    pub files: Vec<PathBuf>,
    /// `PATH` value with `shim_dir` prepended ahead of existing search directories.
    pub path_env: String,
}

/// SDK descriptor emitted by `xdev xcodebuild -showsdks`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct XcodeSdkEntry {
    /// Display name (for example `iOS 18.2`).
    pub display_name: String,
    /// Canonical SDK identifier (for example `iphoneos18.2`).
    pub canonical_name: String,
    /// Platform name (`iphoneos` or `iphonesimulator`).
    pub platform: String,
    /// SDK version string.
    pub sdk_version: String,
}

/// Result of running `xdev xcodebuild` through the Linux `SwiftBuild` stand-in.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct XcodebuildRunResult {
    /// Primary execution or query mode.
    pub mode: XcodebuildMode,
    /// Output for `-list`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_report: Option<XcodeListReport>,
    /// Output for `-showBuildSettings`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_settings: Option<Vec<XcodeBuildSettingsReport>>,
    /// Output for `-version`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_text: Option<String>,
    /// Output for `-showsdks`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdks: Option<Vec<XcodeSdkEntry>>,
    /// Resolved `SwiftBuild` execution plan.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<SwiftBuildPlan>,
    /// Whether `swbuild` / `swift-build` subprocess execution occurred.
    pub executed_swbuild: bool,
}

/// Structured build report emitted by Stage 5.1 Linux framework builders.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct EcosystemBuildReport {
    /// Detected project framework kind.
    pub kind: ProjectKind,
    /// Target app or framework name.
    pub app_name: String,
    /// Resolved iOS bundle identifier when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_identifier: Option<String>,
    /// Path to the built `.app`, `.xcframework`, or build artifact directory.
    pub artifact_path: PathBuf,
    /// Deterministic `NativeFingerprint` SHA-256 hex digest.
    pub fingerprint: String,
    /// True when a valid cached `.app` bundle was reused.
    pub cache_hit: bool,
    /// Isolated shim directory used under `.xdev/build/shims/`.
    pub shim_dir: PathBuf,
    /// Verified `@rpath` `Mach-O` audit when an executable `.app` binary was produced.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rpath_audit: Option<RpathAuditReport>,
    /// Target triple built for this app (`arm64-apple-ios` or simulator slice).
    pub target_triple: String,
    /// True when targeting an iOS Simulator slice.
    pub simulator: bool,
    /// Simulator device UDID when installed onto a simulator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub simulator_udid: Option<String>,
    /// Simulator device name when installed onto a simulator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub simulator_name: Option<String>,
    /// Launched simulator process ID when booted/launched via `simctl`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub simulator_pid: Option<u32>,
    /// Whether the bundle was signed and installed via `xtool` or `simctl`.
    pub installed: bool,
    /// Actionable build diagnostics and notes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Result emitted by `xdev fastlane`, `xdev carthage`, and `xdev pods`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AuxiliaryRunReport {
    /// Auxiliary tool name (`fastlane`, `carthage`, or `cocoapods`).
    pub tool: String,
    /// Subcommand or lane executed.
    pub action: String,
    /// Working directory where the manifest lives.
    pub working_dir: PathBuf,
    /// Isolated shim directory under `.xdev/build/shims/`.
    pub shim_dir: PathBuf,
    /// Whether the underlying tool binary executed (`false` for read-only `plan`).
    pub executed: bool,
    /// Serialized pure-Rust plan details.
    pub plan: serde_json::Value,
}

/// Probes multi-framework and auxiliary ecosystem binaries from [`EnvSnapshot`] without ambient
/// `std::env` calls.
#[must_use]
pub fn probe_ecosystem_tools(env: &EnvSnapshot) -> EcosystemToolProbe {
    let mut dirs = build_eco_search_dirs(env);
    if let Some(xdg_data) = &env.xdg_data_home {
        dirs.push(xdg_data.join("swiftbuild/current"));
    }
    if let Some(home) = &env.home {
        dirs.push(home.join(".local/share/swiftbuild/current"));
    }

    let java_dirs = env.java_home.as_ref().map(|root| [root.join("bin")]);
    let java_path = java_dirs
        .as_ref()
        .map_or(dirs.as_slice(), <[_; 1]>::as_slice);
    EcosystemToolProbe {
        swbuild: find_swbuild_executable(&dirs),
        flutter: find_first_executable(&dirs, &["flutter"]),
        gradle: find_first_executable(&dirs, &["gradle"]),
        java: find_first_executable(java_path, &["java"]),
        javac: find_first_executable(java_path, &["javac"]),
        rustc: find_first_executable(&dirs, &["rustc"]),
        rustup: find_first_executable(&dirs, &["rustup"]),
        cargo: find_first_executable(&dirs, &["cargo"]),
        dotnet: find_first_executable(&dirs, &["dotnet"]),
        pod: find_first_executable(&dirs, &["pod"]),
        carthage: find_first_executable(&dirs, &["carthage"]),
        fastlane: find_first_executable(&dirs, &["fastlane"]),
        bundle: find_first_executable(&dirs, &["bundle"]),
        clang: find_first_executable(&dirs, &["clang"]),
        llvm_ar: find_first_executable(&dirs, &["llvm-ar", "ar"]),
    }
}

fn build_eco_search_dirs(env: &EnvSnapshot) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = env
        .path
        .split(':')
        .filter(|entry| !entry.is_empty())
        .map(PathBuf::from)
        .collect();
    if let Some(home) = &env.home {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".cargo/bin"));
        dirs.push(home.join(".dotnet"));
        dirs.push(home.join(".dotnet/tools"));
        dirs.push(home.join("Applications"));
    }
    dirs
}

fn find_swbuild_executable(dirs: &[PathBuf]) -> Option<PathBuf> {
    if let Some(swbuild) = find_first_executable(dirs, &["swbuild"]) {
        return Some(swbuild);
    }
    for dir in dirs {
        let candidate = dir.join("swift-build");
        if executable(&candidate) && is_standalone_swbuild_binary(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_standalone_swbuild_binary(candidate: &Path) -> bool {
    let check_target = |target: &Path| -> bool {
        let Some(name) = target.file_name().and_then(|n| n.to_str()) else {
            return true;
        };
        !matches!(name, "swift-package" | "swift" | "swift-driver")
    };
    if let Ok(link_target) = fs::read_link(candidate)
        && !check_target(&link_target)
    {
        return false;
    }
    if let Ok(canon) = fs::canonicalize(candidate)
        && !check_target(&canon)
    {
        return false;
    }
    true
}

fn find_first_executable(dirs: &[PathBuf], names: &[&str]) -> Option<PathBuf> {
    for name in names {
        for dir in dirs {
            let candidate = dir.join(name);
            if executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn swift_bin_dir(probe: &ToolchainProbe) -> Option<&Path> {
    probe
        .swift_bin
        .as_deref()?
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
}

fn swift_sibling(probe: &ToolchainProbe, tool: &str) -> Option<PathBuf> {
    let candidate = swift_bin_dir(probe)?.join(tool);
    executable(&candidate).then_some(candidate)
}

/// Materializes isolated executable shims strictly inside `build_root/shims/<scope>/` via
/// [`SafeOutputRoot`] (never mutating `node_modules/` or system paths).
///
/// # Errors
///
/// Returns [`XdevError`] when containment validation or filesystem writes fail.
pub fn ensure_ecosystem_shims(
    build_root: &Path,
    scope: &str,
    probe: &ToolchainProbe,
    eco_probe: &EcosystemToolProbe,
    xdev_exe: Option<&Path>,
    existing_path: &str,
) -> Result<GeneratedShimSet, XdevError> {
    let root = SafeOutputRoot::open_or_create(build_root)?;
    let shims_parent = root.open_subdir(Path::new("shims"))?;
    let scoped = shims_parent.open_subdir(Path::new(scope))?;
    let shim_dir = scoped.path().to_path_buf();

    let sdk_root = probe.darwin_sdk.as_ref().map_or_else(
        || "/opt/darwin.artifactbundle/Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk".to_owned(),
        |s| s.sdk_root.to_string_lossy().into_owned(),
    );
    let sim_sdk_root = probe.darwin_sdk.as_ref().map_or_else(
        || "/opt/darwin.artifactbundle/Developer/Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator.sdk".to_owned(),
        |s| {
            s.sim_sdk_root
                .as_ref()
                .unwrap_or(&s.sdk_root)
                .to_string_lossy()
                .into_owned()
        },
    );
    let sdk_ver = probe
        .darwin_sdk
        .as_ref()
        .map_or_else(|| "27.0".to_owned(), |s| s.sdk_version.clone());
    let lld_path = probe.darwin_sdk.as_ref().map_or_else(
        || "ld64.lld".to_owned(),
        |s| s.ld64_lld.to_string_lossy().into_owned(),
    );
    let xdev_bin = xdev_exe.map_or_else(|| "xdev".to_owned(), |p| p.to_string_lossy().into_owned());
    let clang_bin = eco_probe
        .clang
        .clone()
        .or_else(|| swift_sibling(probe, "clang"))
        .map_or_else(|| "clang".to_owned(), |p| p.to_string_lossy().into_owned());

    let mut files = Vec::new();
    let scripts = build_shim_scripts(&ShimScriptSpec {
        shim_dir: &shim_dir,
        sdk_root: &sdk_root,
        sim_sdk_root: &sim_sdk_root,
        sdk_ver: &sdk_ver,
        lld_path: &lld_path,
        xdev_bin: &xdev_bin,
        clang_bin: &clang_bin,
    });
    for (name, body) in scripts {
        let path = write_executable_shim(&scoped, name, &body)?;
        files.push(path);
    }

    let swift_path = swift_bin_dir(probe)
        .filter(|dir| !std::env::split_paths(existing_path).any(|entry| entry == *dir))
        .map(|dir| prepend_dir_to_path(dir, existing_path));
    let path_env = prepend_dir_to_path(&shim_dir, swift_path.as_deref().unwrap_or(existing_path));
    Ok(GeneratedShimSet {
        shim_dir,
        files,
        path_env,
    })
}

struct ShimScriptSpec<'a> {
    shim_dir: &'a Path,
    sdk_root: &'a str,
    sim_sdk_root: &'a str,
    sdk_ver: &'a str,
    lld_path: &'a str,
    xdev_bin: &'a str,
    clang_bin: &'a str,
}

fn build_shim_scripts(spec: &ShimScriptSpec<'_>) -> Vec<(&'static str, String)> {
    let shim_str = spec.shim_dir.display();
    let sdk_root = spec.sdk_root;
    let sim_sdk_root = spec.sim_sdk_root;
    let sdk_ver = spec.sdk_ver;
    let lld_path = spec.lld_path;
    let xdev_bin = spec.xdev_bin;
    let clang_bin = spec.clang_bin;
    let xcodebuild_sh = format!(
        "#!/bin/sh\nif [ \"$1\" = \"-version\" ]; then\n  printf 'Xcode {sdk_ver}\\nBuild version 27A1\\n'\n  exit 0\nfi\nexec \"{xdev_bin}\" xcodebuild \"$@\"\n"
    );
    let xcrun_sh = format!(
        "#!/bin/sh\nsdk_root=\"${{XDEV_DARWIN_SDK_ROOT:-{sdk_root}}}\"\nsim_sdk_root=\"${{XDEV_DARWIN_SIM_SDK_ROOT:-{sim_sdk_root}}}\"\nactive_sdk=\"$sdk_root\"\ncc_shim=\"{shim_str}/aarch64-apple-ios-cc\"\ncase \"$1\" in\n  --version) echo \"xcrun version 71.\"; exit 0 ;;\n  --sdk|-sdk)\n    case \"$2\" in\n      *simulator*)\n        active_sdk=\"$sim_sdk_root\"\n        cc_shim=\"{shim_str}/aarch64-apple-ios-sim-cc\"\n        ;;\n    esac\n    shift 2 ;;\nesac\ncase \"$1\" in\n  --show-sdk-path) echo \"$active_sdk\"; exit 0 ;;\n  --show-sdk-version|--show-sdk-platform-version) echo \"{sdk_ver}\"; exit 0 ;;\n  -f|--find)\n    case \"$2\" in\n      xcodebuild) echo \"{shim_str}/xcodebuild\"; exit 0 ;;\n      clang|clang++|cc) echo \"$cc_shim\"; exit 0 ;;\n      plutil) echo \"{shim_str}/plutil\"; exit 0 ;;\n      codesign) echo \"{shim_str}/codesign\"; exit 0 ;;\n      ditto) echo \"{shim_str}/ditto\"; exit 0 ;;\n    esac\n    command -v \"$2\" ; exit $? ;;\n  xcodebuild) shift; exec \"{shim_str}/xcodebuild\" \"$@\" ;;\n  simctl) shift; if [ \"$1\" = \"list\" ]; then printf '{{\"devices\":{{}}}}\\n'; exit 0; fi; exit 1 ;;\nesac\nexec \"$@\"\n"
    );
    let cc_device_sh = format!(
        "#!/bin/sh\nsdk_root=\"${{SDKROOT:-{sdk_root}}}\"\nexec \"{clang_bin}\" --target=arm64-apple-ios -isysroot \"$sdk_root\" -fuse-ld=\"{lld_path}\" -mlinker-version=907 \"$@\"\n"
    );
    let cc_sim_sh = format!(
        "#!/bin/sh\nsdk_root=\"${{SDKROOT:-{sim_sdk_root}}}\"\nexec \"{clang_bin}\" --target=arm64-apple-ios-simulator -isysroot \"$sdk_root\" -fuse-ld=\"{lld_path}\" -mlinker-version=907 \"$@\"\n"
    );
    let cc_sim_x64_sh = format!(
        "#!/bin/sh\nsdk_root=\"${{SDKROOT:-{sim_sdk_root}}}\"\nexec \"{clang_bin}\" --target=x86_64-apple-ios-simulator -isysroot \"$sdk_root\" -fuse-ld=\"{lld_path}\" -mlinker-version=907 \"$@\"\n"
    );
    let quoted_exe = crate::nitro_ui::shell_single_quote(xdev_bin);
    let plutil_sh = format!("#!/bin/sh\nexec {quoted_exe} __nitro-shim plutil \"$@\"\n");
    let codesign_sh = "#!/bin/sh\nexit 0\n".to_owned();
    let ditto_sh = "#!/bin/sh\nif [ \"$#\" -ge 2 ]; then\n  src=\"$1\"; dst=\"$2\"\n  mkdir -p \"$(dirname \"$dst\")\"\n  cp -a \"$src\" \"$dst\"\nfi\n".to_owned();
    let ld_sh = format!("#!/bin/sh\nexec \"{lld_path}\" \"$@\"\n");

    vec![
        ("xcodebuild", xcodebuild_sh),
        ("xcrun", xcrun_sh),
        ("aarch64-apple-ios-cc", cc_device_sh),
        ("aarch64-apple-ios-sim-cc", cc_sim_sh),
        ("x86_64-apple-ios-cc", cc_sim_x64_sh),
        ("plutil", plutil_sh),
        ("codesign", codesign_sh),
        ("ditto", ditto_sh),
        ("ld", ld_sh),
    ]
}

fn write_executable_shim(
    root: &SafeOutputRoot,
    name: &str,
    content: &str,
) -> Result<PathBuf, XdevError> {
    let path = root.write_if_changed(Path::new(name), content.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .map_err(|err| XdevError::io(&path, &err))?;
    }
    Ok(path)
}

fn prepend_dir_to_path(dir: &Path, existing: &str) -> String {
    if existing.is_empty() {
        dir.display().to_string()
    } else {
        format!("{}:{existing}", dir.display())
    }
}

/// Ensures an isolated `.NET` `Xcode.app` stub exists inside `.xdev/build/shims/dotnet/Xcode.app`.
///
/// # Errors
///
/// Returns [`XdevError`] when writing inside [`SafeOutputRoot`] fails.
pub fn ensure_dotnet_xcode_stub(
    build_root: &Path,
    probe: &ToolchainProbe,
) -> Result<PathBuf, XdevError> {
    let root = SafeOutputRoot::open_or_create(build_root)?;
    let dotnet_shims = root
        .open_subdir(Path::new("shims"))?
        .open_subdir(Path::new("dotnet"))?;
    let xcode_app = dotnet_shims.open_subdir(Path::new("Xcode.app"))?;
    let contents = xcode_app.open_subdir(Path::new("Contents"))?;
    let sdk_ver = probe
        .darwin_sdk
        .as_ref()
        .map_or_else(|| "27.0".to_owned(), |s| s.sdk_version.clone());

    let mut info = plist::Dictionary::new();
    info.insert(
        "CFBundleShortVersionString".to_owned(),
        plist::Value::String(sdk_ver.clone()),
    );
    info.insert(
        "CFBundleVersion".to_owned(),
        plist::Value::String("27000".to_owned()),
    );
    let info_bytes = encode_xml_plist(&plist::Value::Dictionary(info))?;
    contents.write_if_changed(Path::new("Info.plist"), &info_bytes)?;

    let mut ver_plist = plist::Dictionary::new();
    ver_plist.insert(
        "CFBundleShortVersionString".to_owned(),
        plist::Value::String(sdk_ver),
    );
    ver_plist.insert(
        "ProductBuildVersion".to_owned(),
        plist::Value::String("27A1".to_owned()),
    );
    let ver_bytes = encode_xml_plist(&plist::Value::Dictionary(ver_plist))?;
    contents.write_if_changed(Path::new("version.plist"), &ver_bytes)?;

    let macos_dir = contents.open_subdir(Path::new("MacOS"))?;
    write_executable_shim(&macos_dir, "Xcode", "#!/bin/sh\nexit 0\n")?;
    Ok(xcode_app.path().to_path_buf())
}

// ---------------------------------------------------------------------------
// `xcodebuild` stand-in (pure-Rust `-list` / `-showBuildSettings` + `SwiftBuild` / macOS passthrough)
// ---------------------------------------------------------------------------

/// Plans transparent `macOS` passthrough for `xdev xcodebuild`.
#[must_use]
pub fn plan_xcodebuild_macos_passthrough(
    project_dir: &Path,
    raw_args: &[String],
) -> PassthroughInvocation {
    PassthroughInvocation {
        program: "/usr/bin/xcodebuild".to_owned(),
        args: raw_args.to_vec(),
        cwd: project_dir.to_path_buf(),
    }
}

/// Plans transparent `macOS` passthrough for `xdev fastlane <lane> [dir]`.
///
/// Validates `Fastfile` and lane resolution read-only without creating `.xdev/build/shims/`.
///
/// # Errors
///
/// Returns [`XdevError`] when `Fastfile` or the requested lane is invalid.
pub fn plan_fastlane_macos_passthrough(
    project_dir: &Path,
    lane: &str,
) -> Result<PassthroughInvocation, XdevError> {
    let plan = plan_fastlane(project_dir, lane, project_dir)?;
    let mut program = "fastlane".to_owned();
    let mut args = plan.fastlane_args;
    if plan.working_dir.join("Gemfile").is_file() || project_dir.join("Gemfile").is_file() {
        "bundle".clone_into(&mut program);
        args.insert(0, "exec".to_owned());
        args.insert(1, "fastlane".to_owned());
    }
    Ok(PassthroughInvocation {
        program,
        args,
        cwd: plan.working_dir,
    })
}

/// Plans transparent `macOS` passthrough for `xdev carthage <bootstrap|update> [dir]`.
///
/// `CarthageAction::Plan` stays read-only and returns an `InvalidArgument` error here.
///
/// # Errors
///
/// Returns [`XdevError`] for `Plan` actions or when `Cartfile` validation fails.
pub fn plan_carthage_macos_passthrough(
    project_dir: &Path,
    action: CarthageAction,
) -> Result<PassthroughInvocation, XdevError> {
    if action == CarthageAction::Plan {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "carthage plan is read-only and does not invoke macOS carthage",
        ));
    }
    let plan = plan_carthage(project_dir, action, project_dir)?;
    Ok(PassthroughInvocation {
        program: "carthage".to_owned(),
        args: plan.carthage_args,
        cwd: project_dir.to_path_buf(),
    })
}

/// Plans transparent `macOS` passthrough for `xdev pods install [dir]`.
///
/// `PodsAction::Plan` stays read-only and returns an `InvalidArgument` error here.
///
/// # Errors
///
/// Returns [`XdevError`] for `Plan` actions or when `Podfile` validation fails.
pub fn plan_cocoapods_macos_passthrough(
    project_dir: &Path,
    action: PodsAction,
) -> Result<PassthroughInvocation, XdevError> {
    if action == PodsAction::Plan {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "pods plan is read-only and does not invoke macOS pod",
        ));
    }
    let plan = plan_cocoapods(project_dir, project_dir)?;
    Ok(PassthroughInvocation {
        program: "pod".to_owned(),
        args: plan.pod_args,
        cwd: plan.working_dir,
    })
}

/// Resolves the directory whose cache key should anchor `xdev xcodebuild` artifacts.
///
/// When `-workspace` or `-project` targets a container outside `cwd`, key the cache by that
/// container's parent directory rather than whichever directory `xcodebuild` happened to be
/// invoked from.
fn xcodebuild_cache_anchor(project_dir: &Path, parsed: &XcodebuildCommand) -> PathBuf {
    let Some(explicit) = parsed.workspace.as_deref().or(parsed.project.as_deref()) else {
        return project_dir.to_path_buf();
    };
    let resolved = if explicit.is_absolute() {
        explicit.to_path_buf()
    } else {
        project_dir.join(explicit)
    };
    resolved
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(|| project_dir.to_path_buf(), Path::to_path_buf)
}

/// Runs the Linux `xcodebuild` stand-in: handles `-version`, `-showsdks`, `-list`, and
/// `-showBuildSettings` in pure Rust, and invokes Apple `SwiftBuild` (`swbuild`) for builds.
///
/// # Errors
///
/// Returns [`XdevError`] when container inspection fails, `Bazel` `rules_apple` is detected,
/// or `swbuild` is missing / fails.
pub fn run_xcodebuild_standin(
    project_dir: &Path,
    parsed: &XcodebuildCommand,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    xdev_exe: Option<&Path>,
) -> Result<XcodebuildRunResult, XdevError> {
    let cache_anchor = xcodebuild_cache_anchor(project_dir, parsed);
    let build_root = resolve_build_root(&cache_anchor, env);
    match parsed.mode {
        XcodebuildMode::Version => Ok(run_xcodebuild_version(probe)),
        XcodebuildMode::ShowSdks => Ok(run_xcodebuild_show_sdks(probe)),
        XcodebuildMode::List => {
            let report = inspect_xcode_list(project_dir, parsed)?;
            Ok(XcodebuildRunResult {
                mode: XcodebuildMode::List,
                list_report: Some(report),
                build_settings: None,
                version_text: None,
                sdks: None,
                plan: None,
                executed_swbuild: false,
            })
        }
        XcodebuildMode::ShowBuildSettings => {
            let dd = parsed
                .derived_data_path
                .clone()
                .unwrap_or_else(|| build_root.join("swiftbuild/DerivedData"));
            let settings = inspect_xcode_build_settings(project_dir, parsed, &dd)?;
            Ok(XcodebuildRunResult {
                mode: XcodebuildMode::ShowBuildSettings,
                list_report: None,
                build_settings: Some(settings),
                version_text: None,
                sdks: None,
                plan: None,
                executed_swbuild: false,
            })
        }
        XcodebuildMode::Action | XcodebuildMode::ExportArchive => {
            execute_swbuild_plan(project_dir, parsed, &build_root, probe, env, xdev_exe)
        }
    }
}

fn run_xcodebuild_version(probe: &ToolchainProbe) -> XcodebuildRunResult {
    let ver = probe
        .darwin_sdk
        .as_ref()
        .map_or("27.0", |sdk| sdk.sdk_version.as_str());
    XcodebuildRunResult {
        mode: XcodebuildMode::Version,
        list_report: None,
        build_settings: None,
        version_text: Some(format!("Xcode {ver}\nBuild version 27A1")),
        sdks: None,
        plan: None,
        executed_swbuild: false,
    }
}

fn run_xcodebuild_show_sdks(probe: &ToolchainProbe) -> XcodebuildRunResult {
    let ver = probe
        .darwin_sdk
        .as_ref()
        .map_or_else(|| "27.0".to_owned(), |sdk| sdk.sdk_version.clone());
    let sdks = vec![
        XcodeSdkEntry {
            display_name: format!("iOS {ver}"),
            canonical_name: format!("iphoneos{ver}"),
            platform: "iphoneos".to_owned(),
            sdk_version: ver.clone(),
        },
        XcodeSdkEntry {
            display_name: format!("Simulator - iOS {ver}"),
            canonical_name: format!("iphonesimulator{ver}"),
            platform: "iphonesimulator".to_owned(),
            sdk_version: ver,
        },
    ];
    XcodebuildRunResult {
        mode: XcodebuildMode::ShowSdks,
        list_report: None,
        build_settings: None,
        version_text: None,
        sdks: Some(sdks),
        plan: None,
        executed_swbuild: false,
    }
}

fn execute_swbuild_plan(
    project_dir: &Path,
    parsed: &XcodebuildCommand,
    build_root: &Path,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    xdev_exe: Option<&Path>,
) -> Result<XcodebuildRunResult, XdevError> {
    let toolset = probe
        .darwin_sdk
        .as_ref()
        .map(|s| s.toolset_swb_json.as_path());
    let plan = plan_swift_build(project_dir, parsed, build_root, toolset)?;
    require_generated_xcode_container(plan.container_kind, &plan.container_path)?;
    let eco_probe = probe_ecosystem_tools(env);
    let shims = ensure_ecosystem_shims(
        build_root,
        "swiftbuild",
        probe,
        &eco_probe,
        xdev_exe,
        &env.path,
    )?;

    let swbuild = eco_probe.swbuild.as_deref().ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "swbuild / swift-build not found on PATH (required for SwiftBuild Linux builds)",
        )
        .with_hint(remedy::SWBUILD)
    })?;

    let arg_refs: Vec<&str> = plan.swbuild_args.iter().map(String::as_str).collect();
    let mut extra_env = vec![("PATH", shims.path_env.as_str())];
    let sdk_bundle_str;
    let overlay_platforms_str;
    if let Some(sdk) = &probe.darwin_sdk {
        sdk_bundle_str = sdk.bundle_root.to_string_lossy().into_owned();
        extra_env.push(("DARWIN_SDK_BUNDLE", sdk_bundle_str.as_str()));
        extra_env.push(("SWEETPAD_DARWIN_SDK", sdk_bundle_str.as_str()));
        if xdev_exe.is_some() {
            let safe_root = SafeOutputRoot::open_or_create(build_root)?;
            if let Some(overlay_platforms) = prepare_darwin_platform_overlay_for_build(
                &safe_root,
                &sdk.bundle_root,
                xdev_exe,
                probe.swift_bin.as_deref(),
                probe.swift_cpp_include.as_deref(),
            )? {
                overlay_platforms_str = overlay_platforms.to_string_lossy().into_owned();
                extra_env.push((
                    "XCODE_EXTRA_PLATFORM_FOLDERS",
                    overlay_platforms_str.as_str(),
                ));
            }
        }
    }
    run_checked_ecosystem_cmd(swbuild, &arg_refs, project_dir, &extra_env)?;

    Ok(XcodebuildRunResult {
        mode: parsed.mode,
        list_report: None,
        build_settings: None,
        version_text: None,
        sdks: None,
        plan: Some(plan),
        executed_swbuild: true,
    })
}

// ---------------------------------------------------------------------------
// Linux framework builders
// ---------------------------------------------------------------------------

/// Builds a Swift package containing an `xtool.yml` iOS app manifest on Linux.
///
/// # Errors
///
/// Returns an error for an invalid manifest, missing tools, or a build, staging or install failure.
pub fn run_linux_swift_package_build(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<EcosystemBuildReport, XdevError> {
    let project = &options.project_dir;
    let manifest = XtoolManifest::read(project)?;
    let yaml = &manifest.0;
    let product = swift_product(project, yaml)?;
    let (target, sim_install) = resolve_checked_build_target(options, probe, env)?;
    let root = SafeOutputRoot::open_or_create(&resolve_build_root(project, env))?;
    let req = EcosystemCacheRequest {
        kind: ProjectKind::SwiftPackage,
        options,
        configuration: options.configuration,
        target,
        sim_install: sim_install.as_ref(),
        build_root: root.path(),
        shim_dir: &root.path().join("shims/xtool"),
        xtool_manifest: Some(&manifest),
        probe,
        env,
    };
    let output = project.join("xtool");
    if output.is_symlink() || output.join(format!("{product}.app")).is_symlink() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "refusing symlinked xtool output",
        ));
    }
    if let Some(dest) = &options.output
        && output.is_dir()
    {
        xdev_core::overlay::artifact_destination(&output, dest)?;
    }
    let cache_state = prepare_ecosystem_cache(&req)?;
    if let Some(hit) = cache_state.hit_report {
        return Ok(hit);
    }
    let (xtool, base_swift_path) = xtool_build_tools(probe, env)?;
    let sdk_cache_base = resolve_cache_base(env);
    let swift_path = if let Some(swift_bin) = probe.swift_bin.as_deref() {
        build_swift_tool_path_cached(
            &root,
            swift_bin,
            &env.path,
            env.xdev_exe.as_deref(),
            probe
                .darwin_sdk
                .as_ref()
                .map(|sdk| sdk.bundle_root.as_path()),
            sdk_cache_base.as_deref(),
        )?
    } else {
        base_swift_path
    };
    run_xtool_build_for_triple_with_output(
        xtool,
        project,
        &swift_path,
        options.configuration,
        target.is_simulator().then(|| target.triple()),
        options.output_format,
    )?;
    let source = locate_xtool_app(&output, &product)?;
    if let Some(dest) = &options.output {
        xdev_core::overlay::artifact_destination(&output, dest)?;
    }
    stage_swift_app(&req, cache_state, &source, xtool_scalar(yaml, "bundleID"))
}

/// Builds the Swift package of an `xtool.yml` project for `triple` and returns its app bundle.
pub(crate) fn build_xtool_app(
    xtool: &Path,
    project: &Path,
    path_env: &str,
    configuration: BuildConfiguration,
    triple: &str,
    output_format: OutputFormat,
) -> Result<PathBuf, XdevError> {
    let manifest = XtoolManifest::read(project)?;
    let product = swift_product(project, &manifest.0)?;
    run_xtool_build_for_triple_with_output(
        xtool,
        project,
        path_env,
        configuration,
        Some(triple),
        output_format,
    )?;
    locate_xtool_app(&project.join("xtool"), &product)
}

fn stage_swift_app(
    req: &EcosystemCacheRequest<'_>,
    mut state: EcosystemCacheState,
    source: &Path,
    bundle_id: Option<&str>,
) -> Result<EcosystemBuildReport, XdevError> {
    let name = source
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| XdevError::new(ErrorCode::InvalidManifest, "invalid xtool app filename"))?;
    let artifact_path = cache_app_path(req.build_root, &state.fingerprint, name)?;
    copy_app_bundle_to(source, &artifact_path)?;
    let bundle_identifier = resolve_bundle_id(&artifact_path, bundle_id);
    let (audit, installed, sim_out) = finalize_built_artifact(
        &ArtifactTarget {
            path: &artifact_path,
            app_name: name,
            bundle_id_hint: Some(&bundle_identifier),
            target: req.target,
            sim_install: req.sim_install,
        },
        ArtifactCache::Record(state.slot()),
        req.options,
        req.probe,
        req.env,
    )?;
    Ok(make_ecosystem_report(
        EcosystemReportMeta {
            kind: req.kind,
            app_name: name.to_owned(),
            bundle_identifier: Some(bundle_identifier),
            artifact_path,
            fingerprint: state.fingerprint,
            cache_hit: false,
            shim_dir: req.shim_dir.to_path_buf(),
            notes: Vec::new(),
        },
        req.target,
        audit,
        installed,
        sim_out,
    ))
}

/// Bounded app metadata that SwiftPM's native source fingerprint does not include.
pub struct XtoolManifest(String);

impl std::fmt::Debug for XtoolManifest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("XtoolManifest").finish_non_exhaustive()
    }
}

impl XtoolManifest {
    /// Reads the project's regular `xtool.yml` without following symlinks.
    ///
    /// # Errors
    ///
    /// Returns an error for missing, unreadable, oversized or non-UTF-8 manifests.
    pub fn read(project: &Path) -> Result<Self, XdevError> {
        read_swift_manifest(&project.join("xtool.yml")).map(Self)
    }

    /// Binds the app build settings to the native source and target digest.
    #[must_use]
    pub fn fingerprint(&self, native: &str) -> String {
        use sha2::{Digest, Sha256};
        let digest = Sha256::new()
            .chain_update(native)
            .chain_update(&self.0)
            .finalize();
        format!("{digest:x}")
    }
}

fn read_swift_manifest(path: &Path) -> Result<String, XdevError> {
    use rustix::fs::{Mode, OFlags, open};
    const MANIFEST_BYTES_MAX: u64 = 1024 * 1024;
    let invalid = || {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "{} must be a regular, non-symlink UTF-8 file of at most 1 MiB",
                path.display()
            ),
        )
    };
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match open(path, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) if path.ends_with("xtool.yml") => {
            return Err(
                XdevError::new(ErrorCode::InvalidManifest, "missing xtool.yml").with_hint(
                    "add xtool.yml to build a SwiftPackage as an iOS app with xtool dev build, \
                     or run swift build for libraries",
                ),
            );
        }
        Err(rustix::io::Errno::LOOP) => return Err(invalid()),
        Err(err) => return Err(XdevError::io(path, &err.into())),
    };
    let meta = file.metadata().map_err(|err| XdevError::io(path, &err))?;
    if !meta.is_file() || meta.len() > MANIFEST_BYTES_MAX {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(MANIFEST_BYTES_MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| XdevError::io(path, &err))?;
    if bytes.len() as u64 > MANIFEST_BYTES_MAX {
        return Err(invalid());
    }
    String::from_utf8(bytes).map_err(|_| invalid())
}

// Only top-level scalar hints are needed. xtool validates the full YAML document.
fn xtool_scalar<'a>(yaml: &'a str, key: &str) -> Option<&'a str> {
    let raw = yaml.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name.trim_end() == key).then(|| value.trim())
    })?;
    let value = match raw.chars().next()? {
        quote @ ('"' | '\'') => raw.strip_prefix(quote)?.split_once(quote)?.0,
        '#' => return None,
        _ => raw
            .split_once(" #")
            .map_or(raw, |(value, _)| value.trim_end()),
    };
    (!value.is_empty()).then_some(value)
}

fn swift_package_name(text: &str) -> Option<&str> {
    let (_, package) = text.split_once("Package(")?;
    let (_, name) = package.split_once("name:")?;
    let (name, _) = name.trim_start().strip_prefix('"')?.split_once('"')?;
    (!name.is_empty()).then_some(name)
}

fn swift_product(project: &Path, yaml: &str) -> Result<String, XdevError> {
    let name = if let Some(product) = xtool_scalar(yaml, "product") {
        product.to_owned()
    } else {
        let manifest = read_swift_manifest(&project.join("Package.swift"))?;
        let directory = project
            .canonicalize()
            .map_err(|err| XdevError::io(project, &err))?;
        swift_package_name(&manifest)
            .or_else(|| directory.file_name()?.to_str())
            .ok_or_else(|| {
                XdevError::new(ErrorCode::InvalidManifest, "missing Swift package name")
            })?
            .to_owned()
    };
    validate_app_name(&name)?;
    Ok(name)
}

fn locate_xtool_app(output: &Path, product: &str) -> Result<PathBuf, XdevError> {
    const ENTRIES_MAX: usize = 1024;
    if output.is_symlink() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "refusing symlinked xtool output",
        ));
    }
    let expected = output.join(format!("{product}.app"));
    if expected.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        return Ok(expected);
    }
    let missing = || {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "xtool did not produce {} or a single .app directory",
                expected.display()
            ),
        )
        .with_hint("set product in xtool.yml to the app target name")
    };
    if !output.is_dir() {
        return Err(missing());
    }
    let mut found = None;
    let entries = fs::read_dir(output).map_err(|err| XdevError::io(output, &err))?;
    for (index, entry) in entries.take(ENTRIES_MAX + 1).enumerate() {
        if index == ENTRIES_MAX {
            return Err(missing());
        }
        let entry = entry.map_err(|err| XdevError::io(output, &err))?;
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "app")
            || !entry
                .file_type()
                .map_err(|err| XdevError::io(&path, &err))?
                .is_dir()
        {
            continue;
        }
        if found.is_some() {
            return Err(missing());
        }
        found = Some(path);
    }
    found.ok_or_else(missing)
}

/// Runs a Linux `SwiftBuild` build for [`ProjectKind::XcodeProject`].
///
/// # Errors
///
/// Returns [`XdevError`] when project inspection, `swbuild`, Mach-O verification, or `xtool`
/// installation fails.
pub fn run_linux_xcode_project_build(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    xdev_exe: Option<&Path>,
) -> Result<EcosystemBuildReport, XdevError> {
    check_bazel_rules_apple_unsupported(&options.project_dir)?;
    let (target, sim_install) = resolve_checked_build_target(options, probe, env)?;
    let build_root = resolve_build_root(&options.project_dir, env);
    let cache_state = prepare_ecosystem_cache(&EcosystemCacheRequest {
        kind: ProjectKind::XcodeProject,
        options,
        configuration: options.configuration,
        target,
        sim_install: sim_install.as_ref(),
        build_root: &build_root,
        shim_dir: &build_root.join("shims/swiftbuild"),
        xtool_manifest: None,
        probe,
        env,
    })?;
    if let Some(hit_report) = cache_state.hit_report {
        return Ok(hit_report);
    }

    let xb_cmd = build_xcodebuild_cmd_from_run_ios(options, target);
    let res = run_xcodebuild_standin(&options.project_dir, &xb_cmd, probe, env, xdev_exe)?;
    let plan = res.plan.ok_or_else(|| {
        XdevError::new(ErrorCode::IoError, "SwiftBuild did not return a build plan")
    })?;
    let app_name = plan.selected_scheme.unwrap_or_else(|| "App".to_owned());
    let artifact_path = stage_built_app_bundle(
        &build_root,
        &cache_state.fingerprint,
        &app_name,
        &plan.derived_data_path,
        &plan.derived_data_path,
        target,
    )?;
    let meta = EcosystemReportMeta {
        kind: ProjectKind::XcodeProject,
        app_name,
        bundle_identifier: None,
        artifact_path,
        fingerprint: cache_state.fingerprint,
        cache_hit: false,
        shim_dir: build_root.join("shims/swiftbuild"),
        notes: Vec::new(),
    };
    finish_xcode_project_build(
        options,
        meta,
        cache_state.cache,
        &cache_state.cache_path,
        &(target, sim_install.as_ref()),
        &(probe, env),
    )
}

fn finish_xcode_project_build(
    options: &RunIosOptions,
    meta: EcosystemReportMeta,
    mut cache: NativeBuildCache,
    cache_path: &Path,
    sim: &(LinuxBuildTarget, Option<&SimInstallTarget>),
    runtime: &(&ToolchainProbe, &EnvSnapshot),
) -> Result<EcosystemBuildReport, XdevError> {
    let (target, sim_install) = *sim;
    let (probe, env) = *runtime;
    let (rpath_audit, installed, sim_out) = finalize_built_artifact(
        &ArtifactTarget {
            path: &meta.artifact_path,
            app_name: &meta.app_name,
            bundle_id_hint: None,
            target,
            sim_install,
        },
        ArtifactCache::Record(BuildCacheSlot {
            cache: &mut cache,
            cache_path,
            fingerprint: &meta.fingerprint,
        }),
        options,
        probe,
        env,
    )?;
    Ok(make_ecosystem_report(
        meta,
        target,
        rpath_audit,
        installed,
        sim_out,
    ))
}

/// Refuses a manifest from which the Xcode project has yet to be generated.
pub(crate) fn require_generated_xcode_container(
    kind: xdev_core::ecosystem::XcodeContainerKind,
    path: &Path,
) -> Result<(), XdevError> {
    match kind {
        xdev_core::ecosystem::XcodeContainerKind::TuistManifest => Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "Tuist manifest {} requires generating an Xcode project before the build",
                path.display()
            ),
        )
        .with_hint("run `tuist generate` to materialize .xcworkspace / .xcodeproj first")),
        xdev_core::ecosystem::XcodeContainerKind::XcodeGenSpec => Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "XcodeGen spec {} requires generating an Xcode project before the build",
                path.display()
            ),
        )
        .with_hint("run `xcodegen generate` to materialize .xcodeproj first")),
        xdev_core::ecosystem::XcodeContainerKind::Workspace
        | xdev_core::ecosystem::XcodeContainerKind::Project
        | xdev_core::ecosystem::XcodeContainerKind::SwiftPackage => Ok(()),
    }
}

fn build_xcodebuild_cmd_from_run_ios(
    options: &RunIosOptions,
    target: LinuxBuildTarget,
) -> XcodebuildCommand {
    let cfg = match options.configuration {
        BuildConfiguration::Debug => "Debug",
        BuildConfiguration::Release => "Release",
    };
    let mut build_settings = std::collections::BTreeMap::new();
    let (sdk, dest) = if target.is_simulator() {
        build_settings.insert("ARCHS".to_owned(), target.arch().to_owned());
        build_settings.insert("ONLY_ACTIVE_ARCH".to_owned(), "YES".to_owned());
        ("iphonesimulator", "generic/platform=iOS Simulator")
    } else {
        ("iphoneos", "generic/platform=iOS")
    };
    XcodebuildCommand {
        scheme: options.scheme.clone(),
        configuration: Some(cfg.to_owned()),
        sdk: Some(sdk.to_owned()),
        destinations: vec![dest.to_owned()],
        actions: vec![XcodebuildAction::Build],
        build_settings,
        ..XcodebuildCommand::default()
    }
}

/// Runs the Linux `Flutter` builder (`arm64` device `Release` or iOS Simulator `Debug`/`Release`).
///
/// # Errors
///
/// Returns [`XdevError`] when `pubspec.yaml` validation, `flutter`, Mach-O verification, or
/// installation fails.
pub fn run_linux_flutter_build(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    xdev_exe: Option<&Path>,
) -> Result<EcosystemBuildReport, XdevError> {
    let (target, sim_install) = resolve_checked_build_target(options, probe, env)?;
    let plan = plan_flutter_build_for_target(
        &options.project_dir,
        options.configuration,
        target.to_ecosystem_target(),
    )?;
    let build_root = resolve_build_root(&options.project_dir, env);
    let cache_state = prepare_ecosystem_cache(&EcosystemCacheRequest {
        kind: ProjectKind::Flutter,
        options,
        configuration: plan.effective_configuration,
        target,
        sim_install: sim_install.as_ref(),
        build_root: &build_root,
        shim_dir: &build_root.join("shims/flutter"),
        xtool_manifest: None,
        probe,
        env,
    })?;
    if let Some(hit_report) = cache_state.hit_report {
        return Ok(hit_report);
    }
    execute_flutter_build(
        options,
        &build_root,
        plan,
        target,
        sim_install.as_ref(),
        cache_state,
        probe,
        env,
        xdev_exe,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "runs Flutter subprocess, verifies Mach-O, installs, and records cache"
)]
fn execute_flutter_build(
    options: &RunIosOptions,
    build_root: &Path,
    plan: FlutterBuildPlan,
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    mut cache_state: EcosystemCacheState,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    xdev_exe: Option<&Path>,
) -> Result<EcosystemBuildReport, XdevError> {
    let eco_probe = probe_ecosystem_tools(env);
    let shims = ensure_ecosystem_shims(
        build_root, "flutter", probe, &eco_probe, xdev_exe, &env.path,
    )?;
    run_flutter_subprocess(
        &eco_probe,
        &plan,
        target,
        &options.project_dir,
        &shims,
        probe,
    )?;
    let artifact_path = stage_built_app_bundle(
        build_root,
        &cache_state.fingerprint,
        &plan.app_name,
        &options.project_dir.join("build"),
        &default_flutter_artifact_dir(&options.project_dir, &plan, target),
        target,
    )?;
    let (rpath_audit, installed, sim_out) = finalize_built_artifact(
        &ArtifactTarget {
            path: &artifact_path,
            app_name: &plan.app_name,
            bundle_id_hint: plan.bundle_identifier.as_deref(),
            target,
            sim_install,
        },
        ArtifactCache::Record(cache_state.slot()),
        options,
        probe,
        env,
    )?;

    Ok(make_ecosystem_report(
        EcosystemReportMeta {
            kind: ProjectKind::Flutter,
            app_name: plan.app_name,
            bundle_identifier: plan.bundle_identifier,
            artifact_path,
            fingerprint: cache_state.fingerprint,
            cache_hit: false,
            shim_dir: shims.shim_dir,
            notes: plan.release_only_note.into_iter().collect(),
        },
        target,
        rpath_audit,
        installed,
        sim_out,
    ))
}

fn default_flutter_artifact_dir(
    project_dir: &Path,
    plan: &FlutterBuildPlan,
    target: LinuxBuildTarget,
) -> PathBuf {
    if target.is_simulator() {
        let cfg_name = match plan.effective_configuration {
            BuildConfiguration::Debug => "Debug",
            BuildConfiguration::Release => "Release",
        };
        project_dir.join(format!("build/ios/{cfg_name}-iphonesimulator"))
    } else {
        project_dir.join("build/ios/Release-iphoneos")
    }
}

fn select_sdk_root_for_target(probe: &ToolchainProbe, target: LinuxBuildTarget) -> Option<&Path> {
    if target.is_simulator() {
        probe
            .darwin_sdk
            .as_ref()
            .and_then(|s| s.sim_sdk_root.as_deref())
            .or_else(|| probe.darwin_sdk.as_ref().map(|s| s.sdk_root.as_path()))
    } else {
        probe.darwin_sdk.as_ref().map(|s| s.sdk_root.as_path())
    }
}

fn run_flutter_subprocess(
    eco_probe: &EcosystemToolProbe,
    plan: &FlutterBuildPlan,
    target: LinuxBuildTarget,
    project_dir: &Path,
    shims: &GeneratedShimSet,
    probe: &ToolchainProbe,
) -> Result<(), XdevError> {
    let flutter_bin = eco_probe.flutter.as_deref().ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "flutter binary not found on PATH",
        )
        .with_hint(remedy::FLUTTER)
    })?;
    let args: Vec<&str> = plan
        .flutter_assemble_args
        .iter()
        .map(String::as_str)
        .collect();
    let mode_str = match plan.effective_configuration {
        BuildConfiguration::Debug => "debug",
        BuildConfiguration::Release => "release",
    };
    let mut extra_env = vec![
        ("PATH", shims.path_env.as_str()),
        ("FLUTTER_BUILD_MODE", mode_str),
    ];
    let sdk_str;
    if let Some(sdk_path) = select_sdk_root_for_target(probe, target) {
        sdk_str = sdk_path.to_string_lossy().into_owned();
        extra_env.push(("XDEV_DARWIN_SDK_ROOT", sdk_str.as_str()));
    }
    run_checked_ecosystem_cmd(flutter_bin, &args, project_dir, &extra_env)
}

/// Runs the Linux `Kotlin` Multiplatform (`KMP` / `Compose` Multiplatform) iOS builder.
///
/// # Errors
///
/// Returns [`XdevError`] when `KMP` Gradle planning, `gradlew`/`gradle`, or installation fails.
pub fn run_linux_kmp_build(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    xdev_exe: Option<&Path>,
) -> Result<EcosystemBuildReport, XdevError> {
    let (target, sim_install) = resolve_checked_build_target(options, probe, env)?;
    let plan = plan_kmp_build_for_target(
        &options.project_dir,
        options.configuration,
        target.to_ecosystem_target(),
    )?;
    let build_root = resolve_build_root(&options.project_dir, env);
    let fingerprint = compute_target_fingerprint(
        &options.project_dir,
        ProjectKind::KotlinMultiplatform,
        options.configuration,
        target,
        probe.xtool_version.as_deref(),
        &(probe, env),
    )?;

    let eco_probe = probe_ecosystem_tools(env);
    let shims = ensure_ecosystem_shims(&build_root, "kmp", probe, &eco_probe, xdev_exe, &env.path)?;
    target.emit_linker_note(options.output_format, &mut std::io::stderr());
    run_gradle(&plan, &eco_probe, &shims)?;

    let located_app = plan
        .ios_app_dir
        .as_deref()
        .and_then(|dir| locate_built_app_bundle_for_target(dir, target))
        .or_else(|| locate_built_app_bundle_for_target(&plan.gradle_root, target));
    let is_app = located_app.is_some();
    let artifact_path = located_app.unwrap_or_else(|| plan.gradle_root.join("build"));
    let (rpath_audit, installed, sim_out) = finalize_built_artifact(
        &ArtifactTarget {
            path: &artifact_path,
            app_name: &plan.framework_name,
            bundle_id_hint: None,
            target,
            sim_install: sim_install.as_ref(),
        },
        ArtifactCache::Uncached,
        options,
        probe,
        env,
    )?;
    let notes = build_kmp_notes(plan.requires_cadisable_min_frame_duration, target, is_app);
    Ok(make_ecosystem_report(
        EcosystemReportMeta {
            kind: ProjectKind::KotlinMultiplatform,
            app_name: plan.framework_name,
            bundle_identifier: None,
            artifact_path,
            fingerprint,
            cache_hit: false,
            shim_dir: shims.shim_dir,
            notes,
        },
        target,
        rpath_audit,
        installed,
        sim_out,
    ))
}

fn build_kmp_notes(
    requires_cadisable_min_frame_duration: bool,
    target: LinuxBuildTarget,
    has_app_bundle: bool,
) -> Vec<String> {
    let mut notes = Vec::new();
    if requires_cadisable_min_frame_duration {
        notes.push(
            "Compose Multiplatform active: keep CADisableMinimumFrameDurationOnPhone=true in Info.plist"
                .to_owned(),
        );
    }
    if target.is_simulator() && !has_app_bundle {
        notes.push(
            "KMP Gradle build produced framework artifacts; build the companion iosApp/ Xcode project into a .app bundle to launch on a simulator"
                .to_owned(),
        );
    }
    notes
}

fn run_gradle(
    plan: &KmpBuildPlan,
    eco_probe: &EcosystemToolProbe,
    shims: &GeneratedShimSet,
) -> Result<(), XdevError> {
    let gradle_bin = resolve_gradle_bin(plan, eco_probe)?;
    let mut gradle_args: Vec<&str> = plan.gradle_tasks.iter().map(String::as_str).collect();
    gradle_args.push("--no-daemon");
    let extra_env = vec![
        ("PATH", shims.path_env.as_str()),
        ("KONAN_USE_INTERNAL_SERVER", "true"),
    ];
    run_checked_ecosystem_cmd(&gradle_bin, &gradle_args, &plan.gradle_root, &extra_env).map_err(
        |err| {
            if eco_probe.has_jdk() {
                err
            } else {
                err.with_hint(remedy::JDK)
            }
        },
    )
}

fn resolve_gradle_bin(
    plan: &KmpBuildPlan,
    eco_probe: &EcosystemToolProbe,
) -> Result<PathBuf, XdevError> {
    let gradlew = plan.gradle_root.join("gradlew");
    if gradlew.is_file() {
        if !executable(&gradlew) {
            return Err(XdevError::new(
                ErrorCode::ProjectNotFound,
                "Gradle wrapper is not executable",
            )
            .with_hint("chmod +x ./gradlew"));
        }
        return Ok(gradlew);
    }
    eco_probe.gradle.clone().ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "neither ./gradlew nor `gradle` on PATH was found for KMP build",
        )
        .with_hint(remedy::GRADLE)
    })
}

/// Runs the Linux `Rust` iOS (`Tauri`, `Dioxus`, `Bevy`, generic `Cargo`) builder.
///
/// # Errors
///
/// Returns [`XdevError`] when `Cargo.toml` planning, `cargo`, `.app` staging, or installation
/// fails.
pub fn run_linux_rust_ios_build(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    xdev_exe: Option<&Path>,
) -> Result<EcosystemBuildReport, XdevError> {
    let (target, sim_install) = resolve_checked_build_target(options, probe, env)?;
    let build_root = resolve_build_root(&options.project_dir, env);
    let mut eco_probe = probe_ecosystem_tools(env);
    // Prefer Swift's llvm-ar over the generic ar fallback, but keep an explicit llvm-ar.
    if eco_probe
        .llvm_ar
        .as_ref()
        .is_none_or(|ar| ar.ends_with("ar"))
        && let Some(llvm_ar) = swift_sibling(probe, "llvm-ar")
    {
        eco_probe.llvm_ar = Some(llvm_ar);
    }
    let shims =
        ensure_ecosystem_shims(&build_root, "rust", probe, &eco_probe, xdev_exe, &env.path)?;
    let sdk_root = select_sdk_root_for_target(probe, target);
    let plan = plan_rust_ios_build_for_target(
        &options.project_dir,
        options.configuration,
        target.to_ecosystem_target(),
        &shims.shim_dir,
        sdk_root,
    )?;

    let cache_state = prepare_ecosystem_cache(&EcosystemCacheRequest {
        kind: ProjectKind::RustIos,
        options,
        configuration: options.configuration,
        target,
        sim_install: sim_install.as_ref(),
        build_root: &build_root,
        shim_dir: &shims.shim_dir,
        xtool_manifest: None,
        probe,
        env,
    })?;
    if let Some(hit_report) = cache_state.hit_report {
        return Ok(hit_report);
    }
    execute_rust_ios_build(
        options,
        &build_root,
        plan,
        target,
        sim_install.as_ref(),
        shims,
        &eco_probe,
        cache_state,
        probe,
        env,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "runs cargo build, stages .app bundle, audits Mach-O, and records cache"
)]
fn execute_rust_ios_build(
    options: &RunIosOptions,
    build_root: &Path,
    mut plan: RustIosBuildPlan,
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    shims: GeneratedShimSet,
    eco_probe: &EcosystemToolProbe,
    mut cache_state: EcosystemCacheState,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<EcosystemBuildReport, XdevError> {
    run_rust_cargo_subprocess(eco_probe, &mut plan, &shims)?;

    let app_bundle = stage_rust_app_bundle(
        build_root,
        &cache_state.fingerprint,
        &plan,
        &options.project_dir,
    )?;
    let (rpath_audit, installed, sim_out) = finalize_built_artifact(
        &ArtifactTarget {
            path: &app_bundle,
            app_name: &plan.display_name,
            bundle_id_hint: Some(&plan.bundle_identifier),
            target,
            sim_install,
        },
        ArtifactCache::Record(cache_state.slot()),
        options,
        probe,
        env,
    )?;

    Ok(make_ecosystem_report(
        EcosystemReportMeta {
            kind: ProjectKind::RustIos,
            app_name: plan.display_name,
            bundle_identifier: Some(plan.bundle_identifier),
            artifact_path: app_bundle,
            fingerprint: cache_state.fingerprint,
            cache_hit: false,
            shim_dir: shims.shim_dir,
            notes: Vec::new(),
        },
        target,
        rpath_audit,
        installed,
        sim_out,
    ))
}

#[expect(
    clippy::disallowed_methods,
    reason = "preserve the caller's deployment target at the Cargo process boundary"
)]
fn run_rust_cargo_subprocess(
    tools: &EcosystemToolProbe,
    plan: &mut RustIosBuildPlan,
    shims: &GeneratedShimSet,
) -> Result<(), XdevError> {
    let cargo_bin = tools.cargo.as_deref().ok_or_else(|| {
        XdevError::new(ErrorCode::ProjectNotFound, "cargo binary not found on PATH").with_hint(
            format!(
                "{} && rustup target add {}",
                remedy::RUST,
                plan.target_triple
            ),
        )
    })?;
    if let Ok(target) = std::env::var("IPHONEOS_DEPLOYMENT_TARGET")
        && !target.trim().is_empty()
    {
        plan.min_ios.clone_from(&target);
        plan.darwin_env
            .insert("IPHONEOS_DEPLOYMENT_TARGET".to_owned(), target);
    }
    if let Some(ar) = &tools.llvm_ar {
        let key = format!("AR_{}", plan.target_triple.replace('-', "_"));
        plan.darwin_env
            .insert(key, ar.to_string_lossy().into_owned());
    }
    let args: Vec<&str> = plan.cargo_args.iter().map(String::as_str).collect();
    let mut extra_env: Vec<(&str, &str)> = vec![("PATH", shims.path_env.as_str())];
    for (k, v) in &plan.darwin_env {
        extra_env.push((k.as_str(), v.as_str()));
    }
    run_checked_ecosystem_cmd(cargo_bin, &args, &plan.crate_dir, &extra_env).map_err(|err| {
        let target = format!("rustup target add {}", plan.target_triple);
        if tools.rustc.is_none() || tools.rustup.is_none() {
            return err.with_hint(format!("{} && {target}", remedy::RUST));
        }
        let installed = tools
            .rustup
            .as_deref()
            .and_then(|bin| crate::toolchain::installed_rust_targets(bin, &plan.crate_dir));
        if installed.is_some_and(|list| list.lines().any(|line| line.trim() == plan.target_triple))
        {
            err
        } else {
            err.with_hint(target)
        }
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "read the inherited output directory used by the Cargo subprocess"
)]
fn cargo_target_dir() -> Option<PathBuf> {
    std::env::var_os("CARGO_TARGET_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

fn rust_executable(
    plan: &RustIosBuildPlan,
    project_dir: &Path,
    target_dir: Option<&Path>,
) -> Option<PathBuf> {
    const WORKSPACE_DEPTH_MAX: usize = 64;
    let profile = match plan.configuration {
        BuildConfiguration::Debug => "debug",
        BuildConfiguration::Release => "release",
    };
    // Cargo runs in the member directory, including for relative CARGO_TARGET_DIR values.
    let custom = target_dir.map(|dir| plan.crate_dir.join(dir));
    let local = plan.crate_dir.join("target");
    let workspaces = plan
        .crate_dir
        .ancestors()
        .skip(1)
        .take(WORKSPACE_DEPTH_MAX)
        .take_while(|dir| dir.starts_with(project_dir))
        .filter(|dir| dir.join("Cargo.toml").is_file())
        .map(|dir| dir.join("target"));
    let underscored = plan.package_name.replace('-', "_");
    for root in custom.into_iter().chain([local]).chain(workspaces) {
        let output = root.join(&plan.target_triple).join(profile);
        for name in [&plan.package_name, &underscored] {
            let candidate = output.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn stage_rust_app_bundle(
    build_root: &Path,
    fingerprint_sha256: &str,
    plan: &RustIosBuildPlan,
    project_dir: &Path,
) -> Result<PathBuf, XdevError> {
    let app_dir_parent = fingerprint_app_dir(build_root, fingerprint_sha256);
    let safe_parent = SafeOutputRoot::open_or_create(&app_dir_parent)?;
    let bundle_rel = PathBuf::from(format!("{}.app", plan.display_name));
    let safe_bundle = safe_parent.open_subdir(&bundle_rel)?;

    let plist_bytes = build_rust_info_plist(plan)?;
    safe_bundle.write_if_changed(Path::new("Info.plist"), &plist_bytes)?;
    safe_bundle.write_if_changed(Path::new("PkgInfo"), b"APPL????")?;

    if let Some(candidate_bin) = rust_executable(plan, project_dir, cargo_target_dir().as_deref()) {
        let bytes = fs::read(&candidate_bin).map_err(|err| XdevError::io(&candidate_bin, &err))?;
        let exe_path = safe_bundle.write_if_changed(Path::new(&plan.display_name), &bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&exe_path, fs::Permissions::from_mode(0o755))
                .map_err(|err| XdevError::io(&exe_path, &err))?;
        }
    }
    Ok(safe_bundle.path().to_path_buf())
}

fn build_rust_info_plist(plan: &RustIosBuildPlan) -> Result<Vec<u8>, XdevError> {
    let mut dict = plist::Dictionary::new();
    dict.insert(
        "CFBundleExecutable".to_owned(),
        plist::Value::String(plan.display_name.clone()),
    );
    dict.insert(
        "CFBundleIdentifier".to_owned(),
        plist::Value::String(plan.bundle_identifier.clone()),
    );
    dict.insert(
        "CFBundleName".to_owned(),
        plist::Value::String(plan.display_name.clone()),
    );
    dict.insert(
        "CFBundleShortVersionString".to_owned(),
        plist::Value::String(plan.version.clone()),
    );
    dict.insert(
        "CFBundleVersion".to_owned(),
        plist::Value::String("1".to_owned()),
    );
    dict.insert(
        "CFBundlePackageType".to_owned(),
        plist::Value::String("APPL".to_owned()),
    );
    dict.insert("LSRequiresIPhoneOS".to_owned(), plist::Value::Boolean(true));
    dict.insert(
        "UIDeviceFamily".to_owned(),
        plist::Value::Array(vec![
            plist::Value::Integer(1.into()),
            plist::Value::Integer(2.into()),
        ]),
    );
    let platform_name = if plan.target_triple == "aarch64-apple-ios" {
        "iPhoneOS"
    } else {
        "iPhoneSimulator"
    };
    dict.insert(
        "CFBundleSupportedPlatforms".to_owned(),
        plist::Value::Array(vec![plist::Value::String(platform_name.to_owned())]),
    );
    dict.insert(
        "MinimumOSVersion".to_owned(),
        plist::Value::String(plan.min_ios.clone()),
    );
    dict.insert(
        "UILaunchScreen".to_owned(),
        plist::Value::Dictionary(plist::Dictionary::new()),
    );
    if let Some(delegate) = &plan.scene_delegate_class {
        insert_rust_scene_manifest(&mut dict, delegate);
    }
    encode_xml_plist(&plist::Value::Dictionary(dict))
}

fn insert_rust_scene_manifest(dict: &mut plist::Dictionary, delegate: &str) {
    let mut cfg = plist::Dictionary::new();
    cfg.insert(
        "UISceneConfigurationName".to_owned(),
        plist::Value::String("Default Configuration".to_owned()),
    );
    cfg.insert(
        "UISceneDelegateClassName".to_owned(),
        plist::Value::String(delegate.to_owned()),
    );
    let mut roles = plist::Dictionary::new();
    roles.insert(
        "UIWindowSceneSessionRoleApplication".to_owned(),
        plist::Value::Array(vec![plist::Value::Dictionary(cfg)]),
    );
    let mut manifest = plist::Dictionary::new();
    manifest.insert(
        "UIApplicationSupportsMultipleScenes".to_owned(),
        plist::Value::Boolean(false),
    );
    manifest.insert(
        "UISceneConfigurations".to_owned(),
        plist::Value::Dictionary(roles),
    );
    dict.insert(
        "UIApplicationSceneManifest".to_owned(),
        plist::Value::Dictionary(manifest),
    );
}

/// Runs the Linux `.NET` for `iOS` builder (`NativeAOT` / `PublishAot=true` enforced).
///
/// # Errors
///
/// Returns [`XdevError`] when `PublishAot=true` is missing, `dotnet` is missing, or execution
/// fails.
pub fn run_linux_dotnet_ios_build(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    xdev_exe: Option<&Path>,
) -> Result<EcosystemBuildReport, XdevError> {
    let (target, sim_install) = resolve_checked_build_target(options, probe, env)?;
    let build_root = resolve_build_root(&options.project_dir, env);
    let eco_probe = probe_ecosystem_tools(env);
    let shims = ensure_ecosystem_shims(
        &build_root,
        "dotnet",
        probe,
        &eco_probe,
        xdev_exe,
        &env.path,
    )?;
    let xcode_stub = ensure_dotnet_xcode_stub(&build_root, probe)?;
    let plan = plan_dotnet_ios_build_for_target(
        &options.project_dir,
        options.configuration,
        target.to_ecosystem_target(),
        &xcode_stub,
    )?;
    let fingerprint = compute_target_fingerprint(
        &options.project_dir,
        ProjectKind::DotnetIos,
        options.configuration,
        target,
        probe.xtool_version.as_deref(),
        &(probe, env),
    )?;
    target.emit_linker_note(options.output_format, &mut std::io::stderr());
    execute_dotnet_ios_build(
        options,
        plan,
        target,
        sim_install.as_ref(),
        shims,
        &eco_probe,
        fingerprint,
        probe,
        env,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "runs dotnet build, locates target .app, audits Mach-O, and installs"
)]
fn execute_dotnet_ios_build(
    options: &RunIosOptions,
    plan: DotnetIosBuildPlan,
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    shims: GeneratedShimSet,
    eco_probe: &EcosystemToolProbe,
    fingerprint: String,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<EcosystemBuildReport, XdevError> {
    let dotnet_bin = eco_probe.dotnet.as_deref().ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "dotnet binary not found on PATH",
        )
        .with_hint(remedy::DOTNET)
    })?;
    run_dotnet_subprocess(dotnet_bin, &plan, &options.project_dir, &shims)
        .map_err(|err| err.with_hint("dotnet workload install ios"))?;

    let app_name = plan.application_title.clone().unwrap_or_else(|| {
        plan.csproj_path
            .file_stem()
            .map_or_else(|| "App".to_owned(), |s| s.to_string_lossy().into_owned())
    });
    let artifact_path =
        locate_built_app_bundle_for_target(&options.project_dir.join("bin"), target)
            .unwrap_or_else(|| options.project_dir.join("bin"));
    let (rpath_audit, installed, sim_out) = finalize_built_artifact(
        &ArtifactTarget {
            path: &artifact_path,
            app_name: &app_name,
            bundle_id_hint: plan.application_id.as_deref(),
            target,
            sim_install,
        },
        ArtifactCache::Uncached,
        options,
        probe,
        env,
    )?;

    Ok(make_ecosystem_report(
        EcosystemReportMeta {
            kind: ProjectKind::DotnetIos,
            app_name,
            bundle_identifier: plan.application_id,
            artifact_path,
            fingerprint,
            cache_hit: false,
            shim_dir: shims.shim_dir,
            notes: Vec::new(),
        },
        target,
        rpath_audit,
        installed,
        sim_out,
    ))
}

fn run_dotnet_subprocess(
    dotnet_bin: &Path,
    plan: &DotnetIosBuildPlan,
    project_dir: &Path,
    shims: &GeneratedShimSet,
) -> Result<(), XdevError> {
    let args: Vec<&str> = plan.dotnet_args.iter().map(String::as_str).collect();
    let mut extra_env: Vec<(&str, &str)> = vec![("PATH", shims.path_env.as_str())];
    for (k, v) in &plan.shim_env {
        extra_env.push((k.as_str(), v.as_str()));
    }
    run_checked_ecosystem_cmd(dotnet_bin, &args, project_dir, &extra_env)
}

// ---------------------------------------------------------------------------
// Auxiliary Tool Runners (`Fastlane`, `Carthage`, `CocoaPods`) + macOS Passthrough
// ---------------------------------------------------------------------------

/// Runs `xdev fastlane <lane> [dir]` with isolated Linux shims under `.xdev/build/shims/`.
///
/// On `macOS`, callers plan passthrough via [`plan_fastlane_macos_passthrough`] instead so no shims
/// are created and the wrapped tool's stdout and exit code remain untouched.
///
/// # Errors
///
/// Returns [`XdevError`] when `Fastfile` validation fails or the `fastlane` runner fails.
pub fn run_fastlane(
    project_dir: &Path,
    lane: &str,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    xdev_exe: Option<&Path>,
) -> Result<AuxiliaryRunReport, XdevError> {
    let build_root = resolve_build_root(project_dir, env);
    let shim_dir = build_root.join("shims/fastlane");
    let plan = plan_fastlane(project_dir, lane, &shim_dir)?;
    let eco_probe = probe_ecosystem_tools(env);
    let shims = ensure_ecosystem_shims(
        &build_root,
        "fastlane",
        probe,
        &eco_probe,
        xdev_exe,
        &env.path,
    )?;

    let (prog, full_args) = resolve_fastlane_invocation(project_dir, &plan, &eco_probe)?;
    let arg_refs: Vec<&str> = full_args.iter().map(String::as_str).collect();
    let xdev_str = xdev_exe.map_or_else(|| "xdev".to_owned(), |p| p.to_string_lossy().into_owned());
    let extra_env = vec![
        ("PATH", shims.path_env.as_str()),
        ("XDEV_BIN", xdev_str.as_str()),
        ("FL_SKIP_UPDATE_CHECK", "1"),
    ];
    run_checked_ecosystem_cmd(&prog, &arg_refs, &plan.working_dir, &extra_env)?;

    Ok(AuxiliaryRunReport {
        tool: "fastlane".to_owned(),
        action: lane.to_owned(),
        working_dir: plan.working_dir.clone(),
        shim_dir: shims.shim_dir,
        executed: true,
        plan: serde_json::to_value(&plan).unwrap_or(serde_json::Value::Null),
    })
}

fn resolve_fastlane_invocation(
    project_dir: &Path,
    plan: &xdev_core::ecosystem::FastlanePlan,
    eco_probe: &EcosystemToolProbe,
) -> Result<(PathBuf, Vec<String>), XdevError> {
    if (plan.working_dir.join("Gemfile").is_file() || project_dir.join("Gemfile").is_file())
        && let Some(bundle) = &eco_probe.bundle
    {
        let mut args = vec!["exec".to_owned(), "fastlane".to_owned()];
        args.extend(plan.fastlane_args.iter().cloned());
        return Ok((bundle.clone(), args));
    }
    let fastlane = eco_probe.fastlane.as_deref().ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "fastlane binary not found on PATH",
        )
        .with_hint("install Fastlane (`gem install fastlane` or `bundle install`)")
    })?;
    Ok((fastlane.to_path_buf(), plan.fastlane_args.clone()))
}

/// Runs `xdev carthage <bootstrap|update|plan> [dir]` with isolated Linux shims.
///
/// `CarthageAction::Plan` stays read-only on every host; `macOS` `bootstrap`/`update` dispatch
/// through [`plan_carthage_macos_passthrough`] instead so no shims are created.
///
/// # Errors
///
/// Returns [`XdevError`] when `Cartfile` validation fails or `carthage` fails.
pub fn run_carthage(
    project_dir: &Path,
    action: CarthageAction,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    xdev_exe: Option<&Path>,
) -> Result<AuxiliaryRunReport, XdevError> {
    let build_root = resolve_build_root(project_dir, env);
    let shim_dir = build_root.join("shims/carthage");
    let plan = plan_carthage(project_dir, action, &shim_dir)?;
    if action == CarthageAction::Plan {
        return Ok(AuxiliaryRunReport {
            tool: "carthage".to_owned(),
            action: action.as_str().to_owned(),
            working_dir: plan.working_dir.clone(),
            shim_dir,
            executed: false,
            plan: serde_json::to_value(&plan).unwrap_or(serde_json::Value::Null),
        });
    }

    let eco_probe = probe_ecosystem_tools(env);
    let shims = ensure_ecosystem_shims(
        &build_root,
        "carthage",
        probe,
        &eco_probe,
        xdev_exe,
        &env.path,
    )?;
    let carthage_bin = eco_probe.carthage.as_deref().ok_or_else(|| {
        XdevError::new(
            ErrorCode::ProjectNotFound,
            "carthage binary not found on PATH",
        )
        .with_hint("install Carthage and place it on PATH")
    })?;
    let args: Vec<&str> = plan.carthage_args.iter().map(String::as_str).collect();
    let xdev_str = xdev_exe.map_or_else(|| "xdev".to_owned(), |p| p.to_string_lossy().into_owned());
    let extra_env = vec![
        ("PATH", shims.path_env.as_str()),
        ("XDEV_BIN", xdev_str.as_str()),
    ];
    run_checked_ecosystem_cmd(carthage_bin, &args, project_dir, &extra_env)?;

    Ok(AuxiliaryRunReport {
        tool: "carthage".to_owned(),
        action: action.as_str().to_owned(),
        working_dir: plan.working_dir.clone(),
        shim_dir: shims.shim_dir,
        executed: true,
        plan: serde_json::to_value(&plan).unwrap_or(serde_json::Value::Null),
    })
}

/// Runs `xdev pods <install|plan> [dir]` with isolated Linux shims.
///
/// `PodsAction::Plan` stays read-only on every host; `macOS` `install` dispatches through
/// [`plan_cocoapods_macos_passthrough`] instead so no shims are created.
///
/// # Errors
///
/// Returns [`XdevError`] when `Podfile` validation fails or `pod` fails.
pub fn run_cocoapods(
    project_dir: &Path,
    action: PodsAction,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    xdev_exe: Option<&Path>,
) -> Result<AuxiliaryRunReport, XdevError> {
    let build_root = resolve_build_root(project_dir, env);
    let shim_dir = build_root.join("shims/cocoapods");
    let plan = plan_cocoapods(project_dir, &shim_dir)?;
    if action == PodsAction::Plan {
        return Ok(AuxiliaryRunReport {
            tool: "cocoapods".to_owned(),
            action: action.as_str().to_owned(),
            working_dir: plan.working_dir.clone(),
            shim_dir,
            executed: false,
            plan: serde_json::to_value(&plan).unwrap_or(serde_json::Value::Null),
        });
    }

    let eco_probe = probe_ecosystem_tools(env);
    let shims = ensure_ecosystem_shims(
        &build_root,
        "cocoapods",
        probe,
        &eco_probe,
        xdev_exe,
        &env.path,
    )?;
    let pod_bin = eco_probe.pod.as_deref().ok_or_else(|| {
        XdevError::new(ErrorCode::ProjectNotFound, "pod binary not found on PATH")
            .with_hint("install CocoaPods (`gem install cocoapods`)")
    })?;
    let args: Vec<&str> = plan.pod_args.iter().map(String::as_str).collect();
    let xdev_str = xdev_exe.map_or_else(|| "xdev".to_owned(), |p| p.to_string_lossy().into_owned());
    let extra_env = vec![
        ("PATH", shims.path_env.as_str()),
        ("XDEV_BIN", xdev_str.as_str()),
    ];
    run_checked_ecosystem_cmd(pod_bin, &args, &plan.working_dir, &extra_env)?;

    Ok(AuxiliaryRunReport {
        tool: "cocoapods".to_owned(),
        action: action.as_str().to_owned(),
        working_dir: plan.working_dir.clone(),
        shim_dir: shims.shim_dir,
        executed: true,
        plan: serde_json::to_value(&plan).unwrap_or(serde_json::Value::Null),
    })
}

// ---------------------------------------------------------------------------
// Internal shared execution and artifact finalization helpers
// ---------------------------------------------------------------------------

fn run_checked_ecosystem_cmd(
    program: &Path,
    args: &[&str],
    cwd: &Path,
    extra_env: &[(&str, &str)],
) -> Result<(), XdevError> {
    ensure_build_nofile_limit();
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(child_stderr_stdio())
        .stderr(Stdio::inherit());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let status = cmd.status().map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!("failed running {}: {err}", program.display()),
        )
    })?;
    if !status.success() {
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!("{} exited with status {status}", program.display()),
        ));
    }
    Ok(())
}

struct EcosystemCacheState {
    _lock: File,
    cache: NativeBuildCache,
    cache_path: PathBuf,
    fingerprint: String,
    hit_report: Option<EcosystemBuildReport>,
}

impl EcosystemCacheState {
    fn slot(&mut self) -> BuildCacheSlot<'_> {
        BuildCacheSlot {
            cache: &mut self.cache,
            cache_path: &self.cache_path,
            fingerprint: &self.fingerprint,
        }
    }
}

struct EcosystemCacheRequest<'a> {
    kind: ProjectKind,
    options: &'a RunIosOptions,
    configuration: BuildConfiguration,
    target: LinuxBuildTarget,
    sim_install: Option<&'a SimInstallTarget>,
    build_root: &'a Path,
    shim_dir: &'a Path,
    xtool_manifest: Option<&'a XtoolManifest>,
    probe: &'a ToolchainProbe,
    env: &'a EnvSnapshot,
}

struct EcosystemReportMeta {
    kind: ProjectKind,
    app_name: String,
    bundle_identifier: Option<String>,
    artifact_path: PathBuf,
    fingerprint: String,
    cache_hit: bool,
    shim_dir: PathBuf,
    notes: Vec<String>,
}

fn make_ecosystem_report(
    meta: EcosystemReportMeta,
    target: LinuxBuildTarget,
    rpath_audit: Option<RpathAuditReport>,
    installed: bool,
    sim_out: SimLaunchOutcome,
) -> EcosystemBuildReport {
    EcosystemBuildReport {
        kind: meta.kind,
        app_name: meta.app_name,
        bundle_identifier: meta.bundle_identifier,
        artifact_path: meta.artifact_path,
        fingerprint: meta.fingerprint,
        cache_hit: meta.cache_hit,
        shim_dir: meta.shim_dir,
        rpath_audit,
        target_triple: target.triple().to_owned(),
        simulator: target.is_simulator(),
        simulator_udid: sim_out.udid,
        simulator_name: sim_out.name,
        simulator_pid: sim_out.pid,
        installed,
        notes: meta.notes,
    }
}

fn compute_target_fingerprint(
    project_dir: &Path,
    kind: ProjectKind,
    configuration: BuildConfiguration,
    target: LinuxBuildTarget,
    xtool_version: Option<&str>,
    runtime: &(&ToolchainProbe, &EnvSnapshot),
) -> Result<String, XdevError> {
    let (probe, env) = *runtime;
    let mut fp_ctx = default_fingerprint_context(project_dir, kind, configuration, probe, env);
    fp_ctx.xtool_version = xtool_version.map(str::to_owned);
    fp_ctx.target_triple = target.is_simulator().then(|| target.triple().to_owned());
    Ok(compute_native_fingerprint(project_dir, &fp_ctx)?.sha256)
}

fn prepare_ecosystem_cache(
    req: &EcosystemCacheRequest<'_>,
) -> Result<EcosystemCacheState, XdevError> {
    let lock = lock_build(&SafeOutputRoot::open_or_create(req.build_root)?)?;
    let cache_path = req.build_root.join("fingerprint-cache.json");
    let cache = NativeBuildCache::load_or_empty(&cache_path)?;
    let found = lookup_build(
        req.options,
        &cache,
        req.build_root,
        req.probe.xtool_version.as_deref(),
        &|xtool_version| ecosystem_fingerprint(req, xtool_version),
        &|hit| ecosystem_cache_matches(req, hit),
    )?;
    let hit_report = if let Some(hit) = &found.hit {
        Some(reuse_cached_ecosystem_build(req, hit)?)
    } else {
        req.target
            .emit_linker_note(req.options.output_format, &mut std::io::stderr());
        None
    };
    Ok(EcosystemCacheState {
        _lock: lock,
        cache,
        cache_path,
        fingerprint: found.fingerprint,
        hit_report,
    })
}

fn ecosystem_fingerprint(
    req: &EcosystemCacheRequest<'_>,
    xtool_version: Option<&str>,
) -> Result<String, XdevError> {
    let fingerprint = compute_target_fingerprint(
        &req.options.project_dir,
        req.kind,
        req.configuration,
        req.target,
        xtool_version,
        &(req.probe, req.env),
    )?;
    Ok(match req.xtool_manifest {
        Some(manifest) => manifest.fingerprint(&fingerprint),
        None => fingerprint,
    })
}

fn ecosystem_cache_matches(req: &EcosystemCacheRequest<'_>, hit: &CachedBuildEntry) -> bool {
    let sdk = req.probe.darwin_sdk.as_ref();
    req.kind != ProjectKind::SwiftPackage
        || cache_matches_target(
            hit,
            req.build_root,
            req.target,
            sdk.map(|sdk| sdk.sdk_version.as_str()),
            false,
        )
}

fn reuse_cached_ecosystem_build(
    req: &EcosystemCacheRequest<'_>,
    hit: &CachedBuildEntry,
) -> Result<EcosystemBuildReport, XdevError> {
    let target = req.target;
    let (rpath_audit, installed, sim_out) = finalize_built_artifact(
        &ArtifactTarget {
            path: &hit.app_bundle_path,
            app_name: &hit.app_name,
            bundle_id_hint: Some(&hit.bundle_identifier),
            target,
            sim_install: req.sim_install,
        },
        ArtifactCache::Reused(&hit.fingerprint),
        req.options,
        req.probe,
        req.env,
    )?;
    Ok(EcosystemBuildReport {
        kind: req.kind,
        app_name: hit.app_name.clone(),
        bundle_identifier: Some(hit.bundle_identifier.clone()),
        artifact_path: hit.app_bundle_path.clone(),
        fingerprint: hit.fingerprint.clone(),
        cache_hit: true,
        shim_dir: req.shim_dir.to_path_buf(),
        rpath_audit,
        target_triple: target.triple().to_owned(),
        simulator: target.is_simulator(),
        simulator_udid: sim_out.udid,
        simulator_name: sim_out.name,
        simulator_pid: sim_out.pid,
        installed,
        notes: Vec::new(),
    })
}

struct ArtifactTarget<'a> {
    path: &'a Path,
    app_name: &'a str,
    bundle_id_hint: Option<&'a str>,
    target: LinuxBuildTarget,
    sim_install: Option<&'a SimInstallTarget>,
}

/// How a build artifact relates to the project's fingerprint cache.
enum ArtifactCache<'a> {
    /// Built just now; recorded once verified and before it is installed.
    Record(BuildCacheSlot<'a>),
    /// Found in the cache under this fingerprint.
    Reused(&'a str),
    /// This project kind rebuilds every time.
    Uncached,
}

impl<'a> ArtifactCache<'a> {
    /// Records a fresh bundle and returns the fingerprint a later run can reuse it by.
    fn commit(
        self,
        artifact: &ArtifactTarget<'_>,
        bundle_id: &str,
    ) -> Result<Option<&'a str>, XdevError> {
        match self {
            Self::Record(slot) if artifact.path.join("Info.plist").is_file() => {
                let fingerprint = slot.fingerprint;
                slot.record(artifact.app_name, bundle_id, artifact.path, artifact.target)?;
                Ok(Some(fingerprint))
            }
            Self::Reused(fingerprint) => Ok(Some(fingerprint)),
            Self::Record(_) | Self::Uncached => Ok(None),
        }
    }
}

fn finalize_built_artifact(
    artifact: &ArtifactTarget<'_>,
    cache: ArtifactCache<'_>,
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<(Option<RpathAuditReport>, bool, SimLaunchOutcome), XdevError> {
    let is_app =
        artifact.path.extension().and_then(|e| e.to_str()) == Some("app") && artifact.path.is_dir();
    let has_macho = is_app && has_macho_magic(&artifact.path.join(artifact.app_name));
    if has_macho && artifact.target.is_simulator() {
        prepare_simulator_app_bundle(artifact.path, artifact.app_name, artifact.target, false)?;
    }

    if let Some(out_path) = &options.output
        && is_app
    {
        copy_app_bundle_to(artifact.path, out_path)?;
    }

    let rpath_audit = if has_macho {
        Some(audit_ecosystem_macho(
            artifact.path,
            artifact.app_name,
            artifact.target,
        )?)
    } else {
        None
    };

    if !is_app {
        return Ok((rpath_audit, false, SimLaunchOutcome::default()));
    }
    let bundle_id = resolve_bundle_id(artifact.path, artifact.bundle_id_hint);
    let cached = cache.commit(artifact, &bundle_id)?;
    if wants_install(options) {
        if artifact.target.is_simulator() {
            let sim_out = install_and_launch_on_simulator(
                artifact.sim_install,
                artifact.path,
                &bundle_id,
                &[],
                None,
            )?;
            return Ok((rpath_audit, true, sim_out));
        }
        install_ecosystem_usb(artifact.path, &bundle_id, cached, options, probe, env)?;
        return Ok((rpath_audit, true, SimLaunchOutcome::default()));
    }

    Ok((rpath_audit, false, SimLaunchOutcome::default()))
}

fn audit_ecosystem_macho(
    app_bundle: &Path,
    app_name: &str,
    target: LinuxBuildTarget,
) -> Result<RpathAuditReport, XdevError> {
    let report = verify_app_rpath_dependencies(app_bundle, app_name)?;
    if !report.missing_libraries.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "Link Verification Gate failed: missing @rpath libraries: {}",
                report.missing_libraries.join(", ")
            ),
        ));
    }
    let expected = target.expected_macho_platform();
    if let Some(actual) = report.platform.as_deref()
        && actual != expected
    {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "Link Verification Gate failed: expected Mach-O platform `{expected}` for {}, got `{actual}`",
                target.triple(),
            ),
        ));
    }
    Ok(report)
}

fn xtool_build_tools<'a>(
    probe: &'a ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<(&'a Path, String), XdevError> {
    let xtool_bin = probe.xtool_bin.as_deref().ok_or_else(|| {
        XdevError::new(ErrorCode::ProjectNotFound, "xtool not found on PATH")
            .with_hint(remedy::XTOOL)
    })?;
    let swift_path = probe
        .swift_bin
        .as_deref()
        .map_or_else(|| env.path.clone(), |b| prepend_swift_path(b, &env.path));
    Ok((xtool_bin, swift_path))
}

fn install_ecosystem_usb(
    artifact_path: &Path,
    bundle_id: &str,
    cached_fingerprint: Option<&str>,
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<(), XdevError> {
    let (xtool_bin, swift_path) = xtool_build_tools(probe, env)?;
    let build_root = resolve_build_root(&options.project_dir, env);
    let mut ctx = XtoolInstallContext::new(xtool_bin, &swift_path, env)
        .with_build_root(&build_root)
        .with_xtool_version(probe.xtool_version.as_deref());
    if let Some(fingerprint) = cached_fingerprint {
        ctx = ctx.with_cached_build(fingerprint, options);
    }
    install_and_launch_app_in_context(&ctx, artifact_path, bundle_id, &options.device, &[], None)
}

fn resolve_bundle_id(app_bundle: &Path, hint: Option<&str>) -> String {
    if let Some(id) = hint {
        return id.to_owned();
    }
    let plist_path = app_bundle.join("Info.plist");
    if let Ok(doc) = plist::Value::from_file(plist_path)
        && let Some(id) = doc
            .as_dictionary()
            .and_then(|d| d.get("CFBundleIdentifier"))
            .and_then(plist::Value::as_string)
    {
        return id.to_owned();
    }
    "dev.stackflip.app".to_owned()
}

fn has_macho_magic(exe_path: &Path) -> bool {
    let Ok(mut file) = File::open(exe_path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    if file.read_exact(&mut magic).is_err() {
        return false;
    }
    let val = u32::from_le_bytes(magic);
    matches!(val, 0xfeed_facf | 0xcf_fa_ed_fe | 0xbeba_feca | 0xcafe_babe)
}

fn locate_built_app_bundle_for_target(root: &Path, target: LinuxBuildTarget) -> Option<PathBuf> {
    if !root.is_dir() {
        return None;
    }
    let mut apps = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    while let Some(dir) = stack.pop() {
        visited = visited.saturating_add(1);
        if visited > 512 {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if p.extension().and_then(|e| e.to_str()) == Some("app") {
                    apps.push(p);
                } else {
                    stack.push(p);
                }
            }
        }
    }
    apps.sort();
    apps.into_iter()
        .max_by_key(|p| score_app_bundle_for_target(p, target))
}

fn score_app_bundle_for_target(path: &Path, target: LinuxBuildTarget) -> u8 {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    let looks_sim = lower.contains("iphonesimulator") || lower.contains("iossimulator");
    let looks_dev = lower.contains("iphoneos") || lower.contains("ios-arm64");
    match target {
        LinuxBuildTarget::SimulatorX86_64 => {
            if looks_sim && (lower.contains("x64") || lower.contains("x86_64")) {
                4
            } else if looks_sim {
                3
            } else {
                u8::from(!looks_dev)
            }
        }
        LinuxBuildTarget::SimulatorArm64 => {
            if looks_sim && lower.contains("arm64") {
                4
            } else if looks_sim {
                3
            } else {
                u8::from(!looks_dev)
            }
        }
        LinuxBuildTarget::DeviceArm64 => {
            if looks_dev {
                3
            } else if !looks_sim {
                2
            } else {
                0
            }
        }
    }
}

fn stage_built_app_bundle(
    build_root: &Path,
    fingerprint: &str,
    app_name: &str,
    search_root: &Path,
    fallback: &Path,
    target: LinuxBuildTarget,
) -> Result<PathBuf, XdevError> {
    let built_path = locate_built_app_bundle_for_target(search_root, target);
    let source = built_path.as_deref().unwrap_or(fallback);
    if source.extension().and_then(|e| e.to_str()) == Some("app")
        && source.join("Info.plist").is_file()
    {
        let staged = cache_app_path(build_root, fingerprint, app_name)?;
        copy_app_bundle_to(source, &staged)?;
        return Ok(staged);
    }
    Ok(source.to_path_buf())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;
    use xdev_core::model::HostPlatform;

    use super::*;
    use crate::toolchain::probe_toolchain;

    #[test]
    fn swift_package_reads_top_level_scalars_and_package_name() {
        let yaml = "settings:\n  product: Nested\nproduct: 'My #App' # ignore\nbundleID: dev.test # note\n";
        assert_eq!(xtool_scalar(yaml, "product"), Some("My #App"));
        assert_eq!(xtool_scalar(yaml, "bundleID"), Some("dev.test"));
        assert_eq!(xtool_scalar("product: # missing", "product"), None);
        assert_eq!(xtool_scalar("product: \"Demo\"", "product"), Some("Demo"));
        let swift = "// swift-tools-version: 6.0\nlet package = Package(\n name: \"Wave\",\n targets: [.target(name: \"Other\")])";
        assert_eq!(swift_package_name(swift), Some("Wave"));
        assert_eq!(
            swift_package_name("let package = Package(name: variable)"),
            None
        );
    }

    #[test]
    fn swift_package_prefers_product_then_manifest_name_then_directory() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().join("Fallback");
        fs::create_dir(&project).unwrap();
        let manifest = project.join("Package.swift");
        fs::write(&manifest, r#"let package = Package(name: "Wave")"#).unwrap();
        assert_eq!(swift_product(&project, "product: Tide").unwrap(), "Tide");
        assert_eq!(swift_product(&project, "").unwrap(), "Wave");
        fs::write(&manifest, "let package = Package(name: variable)").unwrap();
        assert_eq!(swift_product(&project, "").unwrap(), "Fallback");
    }

    #[test]
    fn swift_package_selects_only_unambiguous_app_directories() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::write(root.join("File.app"), b"").unwrap();
        assert!(locate_xtool_app(root, "Wave").is_err());
        fs::create_dir(root.join("Solo.app")).unwrap();
        assert_eq!(
            locate_xtool_app(root, "Wave").unwrap(),
            root.join("Solo.app")
        );
        fs::create_dir(root.join("Other.app")).unwrap();
        assert!(locate_xtool_app(root, "Wave").is_err());
        assert_eq!(
            locate_xtool_app(root, "Other").unwrap(),
            root.join("Other.app")
        );
    }

    #[test]
    fn probes_ecosystem_tools_and_writes_contained_shims() {
        let dir = TempDir::new().unwrap();
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        for tool in [
            "swbuild", "flutter", "cargo", "dotnet", "pod", "carthage", "fastlane",
        ] {
            fs::write(bin_dir.join(tool), "#!/bin/sh\nexit 0\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(bin_dir.join(tool), fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let env = EnvSnapshot {
            path: bin_dir.to_string_lossy().into_owned(),
            ..EnvSnapshot::default()
        };
        let eco = probe_ecosystem_tools(&env);
        assert!(eco.swbuild.is_some());
        assert!(eco.flutter.is_some());
        assert!(eco.cargo.is_some());
        assert!(eco.dotnet.is_some());
        assert!(eco.pod.is_some());
        assert!(eco.carthage.is_some());
        assert!(eco.fastlane.is_some());

        let probe = probe_toolchain(HostPlatform::Linux, &env);
        let build_root = dir.path().join(".xdev/build");
        let shims = ensure_ecosystem_shims(&build_root, "cocoapods", &probe, &eco, None, &env.path)
            .unwrap();
        assert!(shims.shim_dir.join("xcrun").is_file());
        assert!(shims.shim_dir.join("xcodebuild").is_file());
        let plutil = fs::read_to_string(shims.shim_dir.join("plutil")).unwrap();
        assert!(plutil.contains("__nitro-shim plutil"));
        assert!(!plutil.contains("python"));

        let xcode_stub = ensure_dotnet_xcode_stub(&build_root, &probe).unwrap();
        assert!(xcode_stub.join("Contents/Info.plist").is_file());
        assert!(xcode_stub.join("Contents/MacOS/Xcode").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn swift_tools_supplement_shims_without_replacing_path_tools() {
        let dir = TempDir::new().unwrap();
        let swift = dir.path().join("toolchain/bin");
        let bin = dir.path().join("bin");
        let build = dir.path().join(".xdev/build");
        let env = EnvSnapshot {
            path: bin.display().to_string(),
            ..EnvSnapshot::default()
        };
        let mut probe = probe_toolchain(HostPlatform::Linux, &env);
        probe.swift_bin = Some(swift.join("swift"));
        let toolchain = SafeOutputRoot::open_or_create(&swift).unwrap();
        for tool in ["swift", "clang", "llvm-ar"] {
            write_executable_shim(&toolchain, tool, "#!/bin/sh\nexit 0\n").unwrap();
        }
        let eco = probe_ecosystem_tools(&env);
        let shims = ensure_ecosystem_shims(&build, "rust", &probe, &eco, None, &env.path).unwrap();
        assert_eq!(
            shims.path_env,
            format!(
                "{}:{}:{}",
                shims.shim_dir.display(),
                swift.display(),
                bin.display()
            )
        );
        let cc = shims.shim_dir.join("aarch64-apple-ios-cc");
        crate::test_support::prepare_generated_shim(&swift.join("clang")).unwrap();
        crate::test_support::prepare_generated_shim(&cc).unwrap();
        assert!(
            Command::new(&cc)
                .env_clear()
                .env("PATH", &bin)
                .status()
                .unwrap()
                .success()
        );

        let system = SafeOutputRoot::open_or_create(&bin).unwrap();
        write_executable_shim(&system, "clang", "#!/bin/sh\nexit 1\n").unwrap();
        let env = EnvSnapshot {
            path: format!("{}:{}", bin.display(), swift.display()),
            ..env
        };
        let eco = probe_ecosystem_tools(&env);
        let shims = ensure_ecosystem_shims(&build, "rust", &probe, &eco, None, &env.path).unwrap();
        assert_eq!(
            shims.path_env,
            format!("{}:{}", shims.shim_dir.display(), env.path)
        );
        crate::test_support::prepare_generated_shim(&bin.join("clang")).unwrap();
        crate::test_support::prepare_generated_shim(&cc).unwrap();
        let cc_status = Command::new(&cc).env_clear().env("PATH", &bin).status();
        assert!(!cc_status.unwrap().success());
    }

    #[test]
    fn xcodebuild_standin_lists_pbxproj_targets_without_external_tools() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("Demo.xcodeproj");
        fs::create_dir_all(&proj).unwrap();
        fs::write(
            proj.join("project.pbxproj"),
            r#"// !$*UTF8*$!
{
  objects = {
    111 = { isa = PBXNativeTarget; buildConfigurationList = 222; name = Demo; productName = Demo; productType = "com.apple.product-type.application"; };
    222 = { isa = XCConfigurationList; buildConfigurations = ( 333 ); };
    333 = { isa = XCBuildConfiguration; buildSettings = { PRODUCT_BUNDLE_IDENTIFIER = "dev.demo.app"; IPHONEOS_DEPLOYMENT_TARGET = 17.0; }; name = Debug; };
  };
}"#,
        )
        .unwrap();
        let env = EnvSnapshot::default();
        let probe = probe_toolchain(HostPlatform::Linux, &env);
        let cmd = XcodebuildCommand {
            project: Some(PathBuf::from("Demo.xcodeproj")),
            mode: XcodebuildMode::List,
            ..XcodebuildCommand::default()
        };
        let res = run_xcodebuild_standin(dir.path(), &cmd, &probe, &env, None).unwrap();
        let list = res.list_report.unwrap();
        assert_eq!(list.targets, vec!["Demo".to_owned()]);
        assert!(!res.executed_swbuild);

        let settings_cmd = XcodebuildCommand {
            project: Some(PathBuf::from("Demo.xcodeproj")),
            mode: XcodebuildMode::ShowBuildSettings,
            ..XcodebuildCommand::default()
        };
        let s_res = run_xcodebuild_standin(dir.path(), &settings_cmd, &probe, &env, None).unwrap();
        let settings = s_res.build_settings.unwrap();
        assert_eq!(
            settings[0]
                .build_settings
                .get("PRODUCT_BUNDLE_IDENTIFIER")
                .map(String::as_str),
            Some("dev.demo.app")
        );
    }

    #[cfg(unix)]
    #[test]
    fn ignores_swiftpm_swift_build_symlink_and_rejects_pre_gen_swbuild() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().unwrap();
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let swift_pkg = bin_dir.join("swift-package");
        fs::write(&swift_pkg, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&swift_pkg, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&swift_pkg, bin_dir.join("swift-build")).unwrap();

        let env = EnvSnapshot {
            path: bin_dir.to_string_lossy().into_owned(),
            ..EnvSnapshot::default()
        };
        let eco = probe_ecosystem_tools(&env);
        assert_eq!(eco.swbuild, None);

        let tuist = dir.path().join("MensaDemo");
        fs::create_dir_all(&tuist).unwrap();
        fs::write(tuist.join("Project.swift"), "import ProjectDescription\n").unwrap();
        let probe = probe_toolchain(HostPlatform::Linux, &env);
        let err = run_xcodebuild_standin(&tuist, &XcodebuildCommand::default(), &probe, &env, None)
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::ProjectNotFound);
        assert!(err.message().contains("Tuist manifest"));
    }

    #[cfg(unix)]
    #[test]
    fn simulator_shims_select_sim_sdk_root() {
        let dir = TempDir::new().unwrap();
        let sdk_bundle = dir.path().join("darwin.artifactbundle");
        let ios_sdk = sdk_bundle.join("iPhoneOS.sdk");
        let sim_sdk = sdk_bundle.join("iPhoneSimulator.sdk");
        fs::create_dir_all(&ios_sdk).unwrap();
        fs::create_dir_all(&sim_sdk).unwrap();
        fs::create_dir_all(sdk_bundle.join("toolset/bin")).unwrap();
        fs::create_dir_all(sdk_bundle.join("usr/lib/swift/iphoneos")).unwrap();
        fs::create_dir_all(sdk_bundle.join("usr/lib/clang/17/lib/darwin")).unwrap();
        fs::write(sdk_bundle.join("toolset-swb.json"), "{}").unwrap();
        fs::write(sdk_bundle.join("toolset/bin/ld64.lld"), "").unwrap();
        fs::write(ios_sdk.join("SDKSettings.json"), r#"{"Version":"26.5"}"#).unwrap();
        fs::write(sim_sdk.join("SDKSettings.json"), r#"{"Version":"26.5"}"#).unwrap();
        fs::write(
            sdk_bundle.join("usr/lib/clang/17/lib/darwin/libclang_rt.ios.a"),
            b"!<arch>\n",
        )
        .unwrap();
        fs::write(
            sdk_bundle.join("swift-sdk.json"),
            r#"{"targetTriples":{"arm64-apple-ios":{"sdkRootPath":"iPhoneOS.sdk","swiftResourcesPath":"usr/lib/swift","librarySearchPaths":["usr/lib/swift/iphoneos"]},"x86_64-apple-ios-simulator":{"sdkRootPath":"iPhoneSimulator.sdk","swiftResourcesPath":"usr/lib/swift","librarySearchPaths":["usr/lib/swift/iphoneos"]}}}"#,
        )
        .unwrap();

        let env = EnvSnapshot {
            path: dir.path().join("bin").to_string_lossy().into_owned(),
            xtoolbox_darwin_sdk: Some(sdk_bundle),
            ..EnvSnapshot::default()
        };
        let probe = probe_toolchain(HostPlatform::Linux, &env);
        let eco = probe_ecosystem_tools(&env);
        let shims = ensure_ecosystem_shims(
            &dir.path().join(".xdev/build"),
            "sim",
            &probe,
            &eco,
            None,
            &env.path,
        )
        .unwrap();

        let x64_cc = fs::read_to_string(shims.shim_dir.join("x86_64-apple-ios-cc")).unwrap();
        assert!(x64_cc.contains("--target=x86_64-apple-ios-simulator"));
        assert!(x64_cc.contains(&sim_sdk.display().to_string()));

        crate::test_support::prepare_generated_shim(&shims.shim_dir.join("xcrun")).unwrap();
        let out_sim = Command::new(shims.shim_dir.join("xcrun"))
            .args(["--sdk", "iphonesimulator", "--show-sdk-path"])
            .output()
            .unwrap();
        assert!(out_sim.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out_sim.stdout).trim(),
            sim_sdk.display().to_string()
        );
    }

    #[test]
    fn locates_simulator_app_bundle_over_device_bundle() {
        let dir = TempDir::new().unwrap();
        let search = dir.path().join("products");
        let dev_app = search.join("Release-iphoneos/Demo.app");
        let sim_x64_app = search.join("Debug-iphonesimulator-x86_64/Demo.app");
        let sim_arm_app = search.join("Debug-iphonesimulator-arm64/Demo.app");
        fs::create_dir_all(&dev_app).unwrap();
        fs::create_dir_all(&sim_x64_app).unwrap();
        fs::create_dir_all(&sim_arm_app).unwrap();
        assert_eq!(
            locate_built_app_bundle_for_target(&search, LinuxBuildTarget::SimulatorX86_64),
            Some(sim_x64_app)
        );
        assert_eq!(
            locate_built_app_bundle_for_target(&search, LinuxBuildTarget::SimulatorArm64),
            Some(sim_arm_app)
        );
        assert_eq!(
            locate_built_app_bundle_for_target(&search, LinuxBuildTarget::DeviceArm64),
            Some(dev_app)
        );
    }

    fn make_test_rust_plan(target_triple: &str, scene: Option<&str>) -> RustIosBuildPlan {
        use std::collections::BTreeMap;
        use xdev_core::ecosystem::RustIosFramework;

        RustIosBuildPlan {
            framework: RustIosFramework::GenericCargo,
            crate_dir: PathBuf::from("crate"),
            manifest_path: PathBuf::from("crate/Cargo.toml"),
            package_name: "demo_ios".to_owned(),
            display_name: "DemoIos".to_owned(),
            bundle_identifier: "com.example.demo-ios".to_owned(),
            version: "0.2.0".to_owned(),
            min_ios: "16.0".to_owned(),
            target_triple: target_triple.to_owned(),
            configuration: BuildConfiguration::Release,
            needs_staticlib_entry: false,
            needs_scene_adapter: scene.is_some(),
            scene_delegate_class: scene.map(str::to_owned),
            resources: Vec::new(),
            cargo_args: Vec::new(),
            darwin_env: BTreeMap::new(),
        }
    }

    #[test]
    fn rust_info_plist_includes_required_release_keys_and_platform_tags() {
        use std::io::Cursor;

        let dev_bytes = build_rust_info_plist(&make_test_rust_plan(
            "aarch64-apple-ios",
            Some("RustSceneAdapter"),
        ))
        .unwrap();
        let dev_val = plist::Value::from_reader_xml(Cursor::new(&dev_bytes)).unwrap();
        let dev_dict = dev_val.as_dictionary().unwrap();
        for (key, expected) in [
            ("CFBundleIdentifier", "com.example.demo-ios"),
            ("CFBundleVersion", "1"),
            ("CFBundleShortVersionString", "0.2.0"),
            ("CFBundleExecutable", "DemoIos"),
            ("MinimumOSVersion", "16.0"),
        ] {
            let actual = dev_dict.get(key).and_then(plist::Value::as_string);
            assert_eq!(actual, Some(expected), "mismatch for key {key}");
        }
        assert_eq!(
            dev_dict
                .get("LSRequiresIPhoneOS")
                .and_then(plist::Value::as_boolean),
            Some(true)
        );
        let families: Vec<i64> = dev_dict
            .get("UIDeviceFamily")
            .and_then(plist::Value::as_array)
            .unwrap()
            .iter()
            .filter_map(plist::Value::as_signed_integer)
            .collect();
        assert_eq!(families, vec![1, 2]);
        let dev_platforms: Vec<&str> = dev_dict
            .get("CFBundleSupportedPlatforms")
            .and_then(plist::Value::as_array)
            .unwrap()
            .iter()
            .filter_map(plist::Value::as_string)
            .collect();
        assert_eq!(dev_platforms, vec!["iPhoneOS"]);
        assert!(dev_dict.contains_key("UIApplicationSceneManifest"));

        // Negative space: simulator target reports iPhoneSimulator (not iPhoneOS) and omits
        // scene manifest when scene_delegate_class is None.
        let sim_bytes =
            build_rust_info_plist(&make_test_rust_plan("x86_64-apple-ios", None)).unwrap();
        let sim_val = plist::Value::from_reader_xml(Cursor::new(&sim_bytes)).unwrap();
        let sim_dict = sim_val.as_dictionary().unwrap();
        let sim_platforms: Vec<&str> = sim_dict
            .get("CFBundleSupportedPlatforms")
            .and_then(plist::Value::as_array)
            .unwrap()
            .iter()
            .filter_map(plist::Value::as_string)
            .collect();
        assert_eq!(sim_platforms, vec!["iPhoneSimulator"]);
        assert!(!sim_dict.contains_key("UIApplicationSceneManifest"));
    }
}
