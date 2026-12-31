//! Stage 3 first-class NitroUI Linux build and install engine.
//!
//! Verified against `margelo/nitro-ui` (`packages/nitro-ui-cli/src/{prepare,appConfig,appPackage,buildIOS}.ts`):
//! `nitro-ui prepare` already runs natively on Linux (`process.platform !== 'win32'`) and emits
//! `.nitro/native/*` + `.nitro/app/Package.swift` (Swift 6.4, C++20, zero CocoaPods).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::fingerprint::{
    CachedBuildEntry, FingerprintContext, NativeBuildCache, compute_native_fingerprint,
};
use xdev_core::macho::RpathAuditReport;
use xdev_core::model::{BuildConfiguration, BundlerPolicy, ProjectKind, RunIosOptions};
use xdev_core::overlay::{SafeOutputRoot, render_xtool_yml};
use xdev_core::pbxproj::read_pbxproj;
use xdev_core::plist_util::{prepare_ios_info_plist, stamp_ios_sdk_info_plist};
use xdev_core::storyboard::compile_launch_storyboard_to_dir;
use xdev_core::vector_pool::{convert_ordered, vector_workers};

use crate::build_cache::{BuildCacheSlot, lookup_build, wants_install};
use crate::build_common::{
    BeforeLaunchHook, BuildPhaseTimings, LinuxBuildTarget, SimInstallTarget, SimLaunchOutcome,
    cache_app_path, cache_matches_target, configured_subdir, copy_app_bundle_to, emit_build_phase,
    finalize_app_bundle_info_plist, install_and_launch_app_in_context,
    install_and_launch_on_simulator, lock_build, prepare_simulator_app_bundle, require_bundle,
    reset_generated, resolve_build_root, resolve_default_packager_host_for_target, run_checked_cmd,
    run_xtool_build_for_triple_with_output, simulator_app_linker_flags, verify_rpath_for_target,
};
use crate::darwin_tools::run_rasterizer;
use crate::toolchain::{EnvSnapshot, ToolchainProbe, find_executable_in_env, resolve_js_runtime};
use crate::xtool_install::XtoolInstallContext;
use crate::xtool_preflight::resolve_checked_build_target;

const FALLBACK_TRANSPARENT_1X1_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0b, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x60, 0x00, 0x02, 0x00,
    0x00, 0x05, 0x00, 0x01, 0x7a, 0x5e, 0xab, 0x3f, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44,
    0xae, 0x42, 0x60, 0x82,
];

/// Parsed `app.json` subset matching `packages/nitro-ui-cli/src/appConfig.ts`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NitroUiAppConfig {
    /// Application name identifier (for example `NitroUIExample`).
    pub name: String,
    /// Optional JS entry point (defaults to `src/index.tsx`).
    #[serde(default = "default_nitro_entry")]
    pub entry: String,
    /// Optional layout engine package name (defaults to `nitro-ui-layout-starlight`).
    #[serde(default)]
    pub layout_engine: Option<String>,
    /// iOS Xcode project configuration.
    #[serde(default)]
    pub ios: NitroUiIosConfig,
}

/// Nested `ios` section of a NitroUI `app.json`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct NitroUiIosConfig {
    /// Relative path to `.xcodeproj` (defaults to `ios/NitroUI.xcodeproj`).
    #[serde(default = "default_nitro_ios_project")]
    pub project: String,
    /// Xcode scheme name (defaults to `NitroUI`).
    #[serde(default = "default_nitro_ios_scheme")]
    pub scheme: String,
    /// Optional application target name override.
    #[serde(default)]
    pub target: Option<String>,
}

impl Default for NitroUiIosConfig {
    fn default() -> Self {
        Self {
            project: default_nitro_ios_project(),
            scheme: default_nitro_ios_scheme(),
            target: None,
        }
    }
}

fn default_nitro_entry() -> String {
    "src/index.tsx".to_owned()
}

fn default_nitro_ios_project() -> String {
    "ios/NitroUI.xcodeproj".to_owned()
}

fn default_nitro_ios_scheme() -> String {
    "NitroUI".to_owned()
}

/// Structured result of a Stage 3 Linux NitroUI iOS build.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NitroUiBuildReport {
    /// App target name.
    pub app_name: String,
    /// Resolved bundle identifier.
    pub bundle_identifier: String,
    /// Path to built `.app` bundle.
    pub app_bundle_path: PathBuf,
    /// Deterministic Native Fingerprint SHA-256 hex digest.
    pub fingerprint: String,
    /// Whether the build reused a cached `.app` via Native Fingerprint hit.
    pub cache_hit: bool,
    /// Verified `@rpath` Link Verification Gate report.
    pub rpath_audit: RpathAuditReport,
    /// Target triple built for this app (`arm64-apple-ios` or simulator slice).
    pub target_triple: String,
    /// True when compiled and signed for an iOS Simulator target.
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
    /// Whether the app was signed and installed over USB or onto a simulator.
    pub installed: bool,
}

/// Reads and parses a NitroUI `app.json` manifest.
///
/// # Errors
///
/// Returns [`XdevError`] if `app.json` is missing or malformed.
pub fn read_nitro_ui_app_config(project_dir: &Path) -> Result<NitroUiAppConfig, XdevError> {
    let path = project_dir.join("app.json");
    let bytes = fs::read(&path).map_err(|err| XdevError::io(&path, &err))?;
    serde_json::from_slice(&bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid NitroUI app.json at {}: {err}", path.display()),
        )
    })
}

/// Fallback Swift `@main` `AppDelegate` used when the project defines no `AppDelegate.swift`.
const DEFAULT_NITRO_APP_DELEGATE_DEV: &str = r"import NitroUIApp
import NitroUIDev
import NitroUIRuntime
import UIKit

@main
final class AppDelegate: NitroUIAppDelegate {
  override func application(
    _ application: UIApplication,
    didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]?
  ) -> Bool {
    nitroUIRegisterAppModules()
    registerDevLoader()
    return super.application(application, didFinishLaunchingWithOptions: launchOptions)
  }
}
";

/// Fallback `AppDelegate` when `.nitro/native/nitro-ui-dev` is not present.
const DEFAULT_NITRO_APP_DELEGATE_PROD: &str = r"import NitroUIApp
import NitroUIRuntime
import UIKit

@main
final class AppDelegate: NitroUIAppDelegate {
  override func application(
    _ application: UIApplication,
    didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]?
  ) -> Bool {
    nitroUIRegisterAppModules()
    return super.application(application, didFinishLaunchingWithOptions: launchOptions)
  }
}
";

/// Renders the thin SwiftPM wrapper `Package.swift` linking `.nitro/app` (`NitroUIApp`) cleanly
/// with zero CocoaPods or Ruby involvement.
#[must_use]
pub fn render_nitro_ui_wrapper_package(
    app_name: &str,
    deployment_target: &str,
    nitro_app_pkg_path: &Path,
    nitro_runtime_pkg_path: Option<&Path>,
    nitro_dev_pkg_path: Option<&Path>,
) -> String {
    render_nitro_ui_wrapper_package_with_linker_flags(
        app_name,
        deployment_target,
        nitro_app_pkg_path,
        nitro_runtime_pkg_path,
        nitro_dev_pkg_path,
        &[],
    )
}

/// Local SwiftPM product referenced by `.nitro/app/Package.swift` for direct wrapper linking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NitroLocalProduct {
    /// Swift module / library product name (for example `"T3Platform"`).
    pub product_name: String,
    /// SwiftPM package identity / directory basename (for example `"app-t3platform"`).
    pub package_name: String,
    /// Filesystem path to the local SwiftPM package directory containing `Package.swift`.
    pub package_path: PathBuf,
}

const MAX_NITRO_APP_DEPS: usize = 256;

fn local_products_from_legacy_paths(
    nitro_runtime_pkg_path: Option<&Path>,
    nitro_dev_pkg_path: Option<&Path>,
) -> Vec<NitroLocalProduct> {
    let mut products = Vec::new();
    if let Some(rt_path) = nitro_runtime_pkg_path {
        products.push(NitroLocalProduct {
            product_name: "NitroUIRuntime".to_owned(),
            package_name: "nitro-ui-runtime".to_owned(),
            package_path: rt_path.to_path_buf(),
        });
    }
    if let Some(dev_path) = nitro_dev_pkg_path {
        products.push(NitroLocalProduct {
            product_name: "NitroUIDev".to_owned(),
            package_name: "nitro-ui-dev".to_owned(),
            package_path: dev_path.to_path_buf(),
        });
    }
    products
}

/// Renders the thin SwiftPM wrapper `Package.swift` linking `.nitro/app` (`NitroUIApp`) cleanly
/// with optional target `linkerSettings` `.unsafeFlags(...)` (for example `-Xlinker -adhoc_codesign`).
#[must_use]
pub fn render_nitro_ui_wrapper_package_with_linker_flags(
    app_name: &str,
    deployment_target: &str,
    nitro_app_pkg_path: &Path,
    nitro_runtime_pkg_path: Option<&Path>,
    nitro_dev_pkg_path: Option<&Path>,
    linker_flags: &[String],
) -> String {
    let products = local_products_from_legacy_paths(nitro_runtime_pkg_path, nitro_dev_pkg_path);
    render_nitro_ui_wrapper_package_with_products(
        app_name,
        deployment_target,
        nitro_app_pkg_path,
        &products,
        linker_flags,
    )
}

/// Renders the thin SwiftPM wrapper `Package.swift` linking `.nitro/app` (`NitroUIApp`) and
/// forwarding all resolved local `.nitro/native/*` products for app target imports.
#[must_use]
pub fn render_nitro_ui_wrapper_package_with_products(
    app_name: &str,
    deployment_target: &str,
    nitro_app_pkg_path: &Path,
    local_products: &[NitroLocalProduct],
    linker_flags: &[String],
) -> String {
    let mut seen_pkg_paths = BTreeSet::new();
    seen_pkg_paths.insert(nitro_app_pkg_path.to_path_buf());
    let mut pkg_deps = vec![format!(
        "        .package(path: {:?}),",
        nitro_app_pkg_path.to_string_lossy()
    )];

    let mut seen_products = BTreeSet::new();
    seen_products.insert(("NitroUIApp".to_owned(), "app".to_owned()));
    let mut target_deps =
        vec!["                .product(name: \"NitroUIApp\", package: \"app\"),".to_owned()];

    for prod in local_products {
        if seen_pkg_paths.insert(prod.package_path.clone()) {
            pkg_deps.push(format!(
                "        .package(path: {:?}),",
                prod.package_path.to_string_lossy()
            ));
        }
        if seen_products.insert((prod.product_name.clone(), prod.package_name.clone())) {
            target_deps.push(format!(
                "                .product(name: {:?}, package: {:?}),",
                prod.product_name, prod.package_name
            ));
        }
    }

    let linker_clause = if linker_flags.is_empty() {
        String::new()
    } else {
        let quoted: Vec<String> = linker_flags.iter().map(|f| format!("{f:?}")).collect();
        format!(
            ",\n            linkerSettings: [.unsafeFlags([{}])]",
            quoted.join(", ")
        )
    };

    format!(
        "// swift-tools-version: 6.2\n\
import PackageDescription\n\
\n\
let package = Package(\n\
    name: {app_name:?},\n\
    platforms: [.iOS({deployment_target:?})],\n\
    products: [.library(name: {app_name:?}, targets: [{app_name:?}])],\n\
    dependencies: [\n\
{}\n\
    ],\n\
    targets: [\n\
        .target(\n\
            name: {app_name:?},\n\
            dependencies: [\n\
{}\n\
            ],\n\
            swiftSettings: [.interoperabilityMode(.Cxx)]{linker_clause}\n\
        ),\n\
    ],\n\
    cxxLanguageStandard: .cxx20\n\
)\n",
        pkg_deps.join("\n"),
        target_deps.join("\n"),
    )
}

/// Executes the Stage 3 Linux NitroUI build pipeline inside `resolve_build_root(project_dir)`.
///
/// # Errors
///
/// Returns [`XdevError`] if `bun`, `swift`, `xtool`, `app.json`, or `.xcodeproj` is missing, or
/// if compilation or the pure-Rust `@rpath` Link Verification Gate fails.
pub fn run_linux_nitro_ui_build(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<NitroUiBuildReport, XdevError> {
    run_linux_nitro_ui_build_with_hook(options, probe, env, None)
}

struct NitroBuildSession<'a> {
    bun_bin: PathBuf,
    xtool_bin: &'a Path,
    xtool_version: Option<&'a str>,
    ios_scheme: String,
    entry: String,
    xcode: NitroXcodeMetadata,
    wrapper_dir: PathBuf,
    build_dir: PathBuf,
    cache_path: PathBuf,
    cache: NativeBuildCache,
    hit: Option<CachedBuildEntry>,
    target: LinuxBuildTarget,
    sim_install: Option<SimInstallTarget>,
    fingerprint: String,
    swift_path: String,
    should_install: bool,
    dev_server_url: Option<String>,
    darwin_sdk_version: Option<String>,
}

impl NitroBuildSession<'_> {
    fn installer<'s>(&'s self, env: &'s EnvSnapshot) -> XtoolInstallContext<'s> {
        XtoolInstallContext::new(self.xtool_bin, &self.swift_path, env)
            .with_build_root(&self.build_dir)
            .with_xtool_version(self.xtool_version)
    }
}

const fn nitro_wrapper_subdir(target: LinuxBuildTarget) -> &'static str {
    match target {
        LinuxBuildTarget::DeviceArm64 => "nitro-ui",
        LinuxBuildTarget::SimulatorX86_64 => "nitro-ui-sim-x86_64",
        LinuxBuildTarget::SimulatorArm64 => "nitro-ui-sim-arm64",
    }
}

fn prepare_nitro_build_session<'a>(
    options: &RunIosOptions,
    probe: &'a ToolchainProbe,
    env: &EnvSnapshot,
) -> Result<NitroBuildSession<'a>, XdevError> {
    let (bun_bin, swift_bin, xtool_bin) = require_nitro_tools(probe)?;
    let app_cfg = read_nitro_ui_app_config(&options.project_dir)?;
    let (target, sim_install) = resolve_checked_build_target(options, probe, env)?;
    emit_build_phase(options.output_format, "[1/3] Preparing NitroUI project...");
    run_nitro_prepare(&bun_bin, &options.project_dir)?;
    let xcodeproj_path = options.project_dir.join(&app_cfg.ios.project);
    let xcode = resolve_nitro_xcode_metadata(&xcodeproj_path, &app_cfg, options.configuration)?;
    let should_install = wants_install(options);
    let root = SafeOutputRoot::open_or_create(&resolve_build_root(&options.project_dir, env))?;
    let build_dir = root.path().to_path_buf();
    let wrapper_dir = build_dir.join(configured_subdir(
        nitro_wrapper_subdir(target),
        options.configuration,
    ));
    let cache_path = build_dir.join("fingerprint-cache.json");
    let packager_host = resolve_default_packager_host_for_target(
        options.configuration,
        options.bundler,
        target,
        env,
    );
    let cache = NativeBuildCache::load_or_empty(&cache_path)?;
    let darwin_sdk_version = probe.darwin_sdk.as_ref().map(|sdk| sdk.sdk_version.clone());
    let has_info_plist = xcode.info_plist_rel.is_some();
    let found = lookup_build(
        options,
        &cache,
        &build_dir,
        probe.xtool_version.as_deref(),
        &|xtool_version| {
            let host = packager_host.clone();
            compute_nitro_fingerprint(options, probe, &app_cfg, target, host, xtool_version)
        },
        &|hit| {
            let sdk = darwin_sdk_version.as_deref();
            cache_matches_target(hit, &build_dir, target, sdk, has_info_plist)
                && (target.is_simulator() || !hit.app_bundle_path.join("main.hbc").exists())
        },
    )?;
    Ok(NitroBuildSession {
        bun_bin,
        xtool_bin,
        xtool_version: probe.xtool_version.as_deref(),
        ios_scheme: app_cfg.ios.scheme,
        entry: app_cfg.entry,
        xcode,
        wrapper_dir,
        build_dir,
        cache_path,
        cache,
        hit: found.hit,
        target,
        sim_install,
        fingerprint: found.fingerprint,
        swift_path: prepare_nitro_swift_path_cached(
            &root,
            swift_bin,
            probe.swift_cpp_include.as_deref(),
            &env.path,
            env.xdev_exe.as_deref(),
            probe
                .darwin_sdk
                .as_ref()
                .map(|sdk| sdk.bundle_root.as_path()),
            crate::build_common::resolve_cache_base(env).as_deref(),
        )?,
        should_install,
        dev_server_url: nitro_dev_server_url(options, packager_host.as_deref()),
        darwin_sdk_version,
    })
}

/// Executes the Stage 3 Linux NitroUI build and invokes `before_launch` right before launch.
///
/// # Errors
///
/// Returns [`XdevError`] if `bun`, `swift`, `xtool`, `app.json`, or `.xcodeproj` is missing,
/// `before_launch` fails, or compilation / pure-Rust `@rpath` checks fail.
pub fn run_linux_nitro_ui_build_with_hook(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    env: &EnvSnapshot,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<NitroUiBuildReport, XdevError> {
    let mut timings = BuildPhaseTimings::new();
    let _lock = lock_build(&SafeOutputRoot::open_or_create(&resolve_build_root(
        &options.project_dir,
        env,
    ))?)?;
    let mut session = prepare_nitro_build_session(options, probe, env)?;
    let report = if let Some(hit) = &session.hit {
        let t_pkg = Instant::now();
        let cached = reuse_cached_nitro_build(
            options,
            hit,
            session.target,
            session.sim_install.as_ref(),
            session.installer(env),
            session.dev_server_url.as_deref(),
            session.should_install,
            before_launch,
        )?;
        timings.package = t_pkg.elapsed();
        cached
    } else {
        session
            .target
            .emit_linker_note(options.output_format, &mut std::io::stderr());
        build_fresh_nitro_ui(options, &mut session, env, before_launch, &mut timings)?
    };
    if options.configuration == BuildConfiguration::Debug
        && options.bundler == BundlerPolicy::Start
        && options.output.is_none()
    {
        drop(mirror_nitro_last_build_app(
            &options.project_dir,
            &session.entry,
            &session.ios_scheme,
            &report.app_bundle_path,
        ));
    }
    timings.emit_if_human(options.output_format);
    Ok(report)
}

fn resolve_nitro_derived_base(project_dir: &Path, entry: &str) -> PathBuf {
    let rel = Path::new(entry);
    if rel.is_absolute() || rel.components().any(|part| part == Component::ParentDir) {
        return project_dir.to_path_buf();
    }
    let resolved = project_dir.join(rel);
    match resolved.parent().and_then(Path::parent) {
        Some(base) if base.starts_with(project_dir) => base.to_path_buf(),
        _ => project_dir.to_path_buf(),
    }
}

fn mirror_nitro_last_build_app(
    project_dir: &Path,
    entry: &str,
    scheme: &str,
    app_bundle_path: &Path,
) -> Result<(), XdevError> {
    if scheme.is_empty()
        || scheme.contains('/')
        || scheme.contains('\\')
        || scheme.contains("..")
        || crate::build_common::validate_app_name(scheme).is_err()
    {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("unsafe NitroUI iOS scheme '{scheme}'"),
        ));
    }
    let derived_base = resolve_nitro_derived_base(project_dir, entry);
    let nitro_dir = derived_base.join(".nitro");
    let exists_non_symlink = fs::symlink_metadata(&nitro_dir)
        .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink());
    if !exists_non_symlink {
        return Ok(());
    }
    let root = SafeOutputRoot::open_or_create(&nitro_dir)?;
    let rel_dst = PathBuf::from("ios")
        .join("Build")
        .join("Products")
        .join("Debug-iphonesimulator")
        .join(format!("{scheme}.app"));
    let dst_app = root.assert_contained(&rel_dst)?;
    copy_app_bundle_to(app_bundle_path, &dst_app)
}

fn build_fresh_nitro_ui(
    options: &RunIosOptions,
    session: &mut NitroBuildSession<'_>,
    env: &EnvSnapshot,
    before_launch: Option<BeforeLaunchHook<'_>>,
    timings: &mut BuildPhaseTimings,
) -> Result<NitroUiBuildReport, XdevError> {
    let t_codegen = Instant::now();
    let wrapper_root = SafeOutputRoot::open_or_create(&session.wrapper_dir)?;
    let resource_entries =
        prepare_nitro_runtime_resources(options, &wrapper_root, &session.bun_bin, env)?;
    stage_nitro_wrapper_package_with_sdk(
        &wrapper_root,
        &options.project_dir,
        &session.xcode,
        session.target,
        options.port,
        &resource_entries,
        session.darwin_sdk_version.as_deref(),
    )?;
    timings.codegen = t_codegen.elapsed();

    let (app_bundle_path, rpath_audit, sim_out) = compile_and_install_nitro_app(
        options,
        session,
        &wrapper_root,
        env,
        before_launch,
        timings,
    )?;

    Ok(NitroUiBuildReport {
        app_name: session.xcode.app_name.clone(),
        bundle_identifier: session.xcode.bundle_id.clone(),
        app_bundle_path,
        fingerprint: session.fingerprint.clone(),
        cache_hit: false,
        rpath_audit,
        target_triple: session.target.triple().to_owned(),
        simulator: session.target.is_simulator(),
        simulator_udid: sim_out.udid,
        simulator_name: sim_out.name,
        simulator_pid: sim_out.pid,
        installed: session.should_install,
    })
}

fn require_nitro_tools(probe: &ToolchainProbe) -> Result<(PathBuf, &Path, &Path), XdevError> {
    let js_rt = resolve_js_runtime(ProjectKind::NitroUi, probe)?;
    let swift_bin = probe
        .swift_bin
        .as_deref()
        .ok_or_else(|| XdevError::new(ErrorCode::ProjectNotFound, "Swift toolchain not found"))?;
    let xtool_bin = probe
        .xtool_bin
        .as_deref()
        .ok_or_else(|| XdevError::new(ErrorCode::ProjectNotFound, "xtool not found on PATH"))?;
    Ok((js_rt.binary, swift_bin, xtool_bin))
}

fn nitro_dev_server_url(options: &RunIosOptions, packager_host: Option<&str>) -> Option<String> {
    if options.configuration == BuildConfiguration::Debug && options.bundler == BundlerPolicy::Start
    {
        let host = packager_host.unwrap_or("127.0.0.1");
        return Some(format!("http://{host}:{}", options.port));
    }
    None
}

pub(crate) enum SvgRasterizer {
    RsvgConvert(PathBuf),
    Resvg(PathBuf),
    ImageMagick(PathBuf),
    Inkscape(PathBuf),
}

/// Finds an SVG converter, preferring dedicated renderers: `ImageMagick` without librsvg falls back
/// to an internal renderer that ignores much of SVG.
pub(crate) fn find_svg_rasterizer(env: &EnvSnapshot) -> Option<SvgRasterizer> {
    let find = |name| find_executable_in_env(env, name);
    find("rsvg-convert")
        .map(SvgRasterizer::RsvgConvert)
        .or_else(|| find("resvg").map(SvgRasterizer::Resvg))
        .or_else(|| find("magick").map(SvgRasterizer::ImageMagick))
        .or_else(|| find("convert").map(SvgRasterizer::ImageMagick))
        .or_else(|| find("inkscape").map(SvgRasterizer::Inkscape))
}

fn find_jpeg_converter(env: &EnvSnapshot) -> Option<PathBuf> {
    find_executable_in_env(env, "magick").or_else(|| find_executable_in_env(env, "convert"))
}

pub(crate) fn rasterize_svg_to_png(
    tool: &SvgRasterizer,
    svg_path: &Path,
    dst_png: &Path,
    scale: u8,
) -> bool {
    let dpi = match scale {
        2 => "192",
        3 => "288",
        _ => "96",
    };
    let zoom = match scale {
        2 => "2",
        3 => "3",
        _ => "1",
    };
    match tool {
        SvgRasterizer::RsvgConvert(bin) => run_rasterizer(bin, dst_png, |command, out| {
            command.args(["-z", zoom]).arg(svg_path).arg("-o").arg(out);
        }),
        SvgRasterizer::Resvg(bin) => run_rasterizer(bin, dst_png, |command, out| {
            command.args(["--zoom", zoom]).arg(svg_path).arg(out);
        }),
        SvgRasterizer::ImageMagick(bin) => run_rasterizer(bin, dst_png, |command, out| {
            command
                .args(["-background", "none", "-density", dpi])
                .arg(svg_path)
                // Timestamps would make the PNG differ between builds.
                .arg("-strip")
                .arg(out);
        }),
        SvgRasterizer::Inkscape(bin) => run_rasterizer(bin, dst_png, |command, out| {
            command
                .arg(svg_path)
                .arg("--export-type=png")
                .arg(format!("--export-dpi={dpi}"))
                .arg(format!("--export-filename={}", out.display()));
        }),
    }
}

fn convert_jpeg_to_png(tool: &Path, src: &Path, dst_png: &Path) -> bool {
    let status = Command::new(tool)
        .arg(src)
        .arg(dst_png)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let ok = status.is_ok_and(|s| s.success())
        && fs::symlink_metadata(dst_png).is_ok_and(|meta| meta.is_file() && meta.len() > 0);
    if !ok {
        drop(fs::remove_file(dst_png));
    }
    ok
}

/// Finished conversions: the source image and scale, and the temporary file with the result.
type ConvertedSvgs = BTreeMap<(PathBuf, u8), PathBuf>;

/// Converts the `image.svg` of every imageset at scales 1 to 3, several at the same time.
///
/// The files get temporary names, so that the caller alone decides the order in which results
/// replace each other. Failed conversions are left out.
fn convert_imageset_svgs(
    res_root: &SafeOutputRoot,
    sets: &[PathBuf],
    rasterizer: Option<&SvgRasterizer>,
) -> Result<ConvertedSvgs, XdevError> {
    let Some(tool) = rasterizer else {
        return Ok(ConvertedSvgs::new());
    };
    let mut jobs = Vec::new();
    for svg_path in sets.iter().map(|set| set.join("image.svg")) {
        if !is_regular_file(&svg_path) {
            continue;
        }
        for scale in 1..=3u8 {
            let temporary = format!(".vector-{}.png", jobs.len());
            let dst = res_root.assert_contained(Path::new(&temporary))?;
            jobs.push(((svg_path.clone(), scale), dst));
        }
    }
    let converted = convert_ordered(&jobs, vector_workers(), |((src, scale), dst)| {
        rasterize_svg_to_png(tool, src, dst, *scale)
    });
    Ok(jobs
        .into_iter()
        .zip(converted)
        .filter_map(|(job, is_converted)| is_converted.then_some(job))
        .collect())
}

fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
}

fn stage_imageset_svg(
    res_root: &SafeOutputRoot,
    stem: &str,
    svg_path: &Path,
    converted: &ConvertedSvgs,
) -> Result<Vec<String>, XdevError> {
    let mut staged = Vec::new();
    for (scale, dst_name) in [
        (1u8, format!("{stem}.png")),
        (2u8, format!("{stem}@2x.png")),
        (3u8, format!("{stem}@3x.png")),
    ] {
        let dst_path = res_root.assert_contained(Path::new(&dst_name))?;
        if let Some(png) = converted.get(&(svg_path.to_path_buf(), scale)) {
            fs::rename(png, &dst_path).map_err(|err| XdevError::io(&dst_path, &err))?;
            staged.push(format!("Resources/{dst_name}"));
        }
    }
    if staged.is_empty() {
        let fallback_name = format!("{stem}.png");
        res_root.write_regenerable_if_changed(
            Path::new(&fallback_name),
            FALLBACK_TRANSPARENT_1X1_PNG,
        )?;
        staged.push(format!("Resources/{fallback_name}"));
    }
    Ok(staged)
}

fn stage_imageset_bitmaps(
    res_root: &SafeOutputRoot,
    imageset_dir: &Path,
    stem: &str,
    jpeg_tool: Option<&Path>,
) -> Result<Vec<String>, XdevError> {
    let mut staged = Vec::new();
    for (suffix, dst_name) in [
        ("@1x", format!("{stem}.png")),
        ("@2x", format!("{stem}@2x.png")),
        ("@3x", format!("{stem}@3x.png")),
    ] {
        let png_src = imageset_dir.join(format!("image{suffix}.png"));
        if fs::symlink_metadata(&png_src).is_ok_and(|meta| meta.is_file()) {
            let bytes = fs::read(&png_src).map_err(|err| XdevError::io(&png_src, &err))?;
            res_root.write_regenerable_if_changed(Path::new(&dst_name), &bytes)?;
            staged.push(format!("Resources/{dst_name}"));
            continue;
        }
        let Some(tool) = jpeg_tool else {
            continue;
        };
        let jpeg_src = ["jpg", "jpeg"]
            .into_iter()
            .map(|ext| imageset_dir.join(format!("image{suffix}.{ext}")))
            .find(|path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()));
        if let Some(src) = jpeg_src {
            let dst_path = res_root.assert_contained(Path::new(&dst_name))?;
            if convert_jpeg_to_png(tool, &src, &dst_path) {
                staged.push(format!("Resources/{dst_name}"));
            }
        }
    }
    Ok(staged)
}

fn stage_nitro_asset_catalog_images(
    asset_catalog: &Path,
    wrapper_root: &SafeOutputRoot,
    env: &EnvSnapshot,
) -> Result<Vec<String>, XdevError> {
    if !asset_catalog.is_dir() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(asset_catalog).map_err(|err| XdevError::io(asset_catalog, &err))?;
    let mut sets = Vec::new();
    for entry_res in entries {
        let entry = entry_res.map_err(|err| XdevError::io(asset_catalog, &err))?;
        let path = entry.path();
        let is_dir = fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir());
        let is_imageset = path.extension().and_then(|ext| ext.to_str()) == Some("imageset");
        if is_dir && is_imageset {
            sets.push(path);
        }
    }
    sets.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    if sets.is_empty() {
        return Ok(Vec::new());
    }

    let res_root = wrapper_root.open_subdir(Path::new("Resources"))?;
    let converted = convert_imageset_svgs(&res_root, &sets, find_svg_rasterizer(env).as_ref())?;
    let jpeg_tool = find_jpeg_converter(env);
    let mut staged = Vec::new();
    for imageset_dir in sets {
        let Some(stem) = safe_resource_stem(&imageset_dir) else {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("unsafe imageset directory: {}", imageset_dir.display()),
            ));
        };
        let svg_path = imageset_dir.join("image.svg");
        if is_regular_file(&svg_path) {
            staged.extend(stage_imageset_svg(&res_root, stem, &svg_path, &converted)?);
        } else {
            staged.extend(stage_imageset_bitmaps(
                &res_root,
                &imageset_dir,
                stem,
                jpeg_tool.as_deref(),
            )?);
        }
    }
    Ok(staged)
}

fn run_nitro_bundle_for_assets(
    bun_bin: &Path,
    project_dir: &Path,
    bundle_out: &Path,
    asset_catalog: &Path,
    release: bool,
) -> Result<(), XdevError> {
    let out_str = bundle_out.to_string_lossy().into_owned();
    let asset_catalog_str = asset_catalog.to_string_lossy().into_owned();
    let mut args = vec![
        "run",
        "nitro-ui",
        "bundle",
        "--platform",
        "ios",
        "--output",
        &out_str,
        "--asset-catalog",
        &asset_catalog_str,
    ];
    if release {
        args.push("--release");
    }
    run_checked_cmd(bun_bin, &args, project_dir, &[])
}

fn prepare_nitro_runtime_resources(
    options: &RunIosOptions,
    wrapper_root: &SafeOutputRoot,
    bun_bin: &Path,
    env: &EnvSnapshot,
) -> Result<Vec<String>, XdevError> {
    reset_generated(wrapper_root, "Resources")?;
    reset_generated(wrapper_root, "Assets")?;
    let embed_bundle = options.configuration == BuildConfiguration::Release
        || options.bundler == BundlerPolicy::Skip;
    let assets_root = wrapper_root.open_subdir(Path::new("Assets"))?;
    let asset_catalog = assets_root.assert_contained(Path::new("NitroUIImages.xcassets"))?;

    let mut staged = if embed_bundle {
        let res_root = wrapper_root.open_subdir(Path::new("Resources"))?;
        let bundle_out = res_root.assert_contained(Path::new("main.hbc"))?;
        run_nitro_bundle_for_assets(
            bun_bin,
            &options.project_dir,
            &bundle_out,
            &asset_catalog,
            options.configuration == BuildConfiguration::Release,
        )?;
        require_bundle(&bundle_out)?;
        vec!["Resources/main.hbc".to_owned()]
    } else {
        if bun_bin.is_file() && options.project_dir.join("app.json").is_file() {
            let bundle_out = assets_root.assert_contained(Path::new("debug-bundle.js"))?;
            run_nitro_bundle_for_assets(
                bun_bin,
                &options.project_dir,
                &bundle_out,
                &asset_catalog,
                false,
            )?;
        }
        Vec::new()
    };

    staged.extend(stage_nitro_asset_catalog_images(
        &asset_catalog,
        wrapper_root,
        env,
    )?);
    Ok(staged)
}

fn strip_stale_nitro_hbc_in_app(app_bundle_path: &Path) -> Result<(), XdevError> {
    let stale_hbc = app_bundle_path.join("main.hbc");
    if stale_hbc.is_file() {
        fs::remove_file(&stale_hbc).map_err(|err| XdevError::io(&stale_hbc, &err))?;
    }
    Ok(())
}

fn compile_and_install_nitro_app(
    options: &RunIosOptions,
    session: &mut NitroBuildSession<'_>,
    wrapper_root: &SafeOutputRoot,
    env: &EnvSnapshot,
    before_launch: Option<BeforeLaunchHook<'_>>,
    timings: &mut BuildPhaseTimings,
) -> Result<(PathBuf, RpathAuditReport, SimLaunchOutcome), XdevError> {
    let target = session.target;
    let app_name = session.xcode.app_name.as_str();
    reset_generated(wrapper_root, "xtool")?;
    let triple_opt = target.is_simulator().then(|| target.triple());
    emit_build_phase(
        options.output_format,
        &format!(
            "[2/3] Compiling NitroUI app via xtool ({})...",
            target.triple()
        ),
    );
    let t_swift = Instant::now();
    run_xtool_build_for_triple_with_output(
        session.xtool_bin,
        wrapper_root.path(),
        &session.swift_path,
        options.configuration,
        triple_opt,
        options.output_format,
    )?;
    timings.swift = t_swift.elapsed();
    let t_pkg = Instant::now();
    let built_app_path = wrapper_root
        .path()
        .join("xtool")
        .join(format!("{app_name}.app"));
    emit_build_phase(
        options.output_format,
        &format!("[3/3] Verifying Mach-O gates and preparing {app_name}..."),
    );
    if session.dev_server_url.is_some() {
        strip_stale_nitro_hbc_in_app(&built_app_path)?;
    }
    if target.is_simulator() {
        prepare_simulator_app_bundle(&built_app_path, app_name, target, false)?;
    } else {
        finalize_app_bundle_info_plist(&built_app_path)?;
    }
    let rpath_audit = verify_rpath_for_target(&built_app_path, app_name, target)?;
    let app_bundle_path = cache_app_path(&session.build_dir, &session.fingerprint, app_name)?;
    copy_app_bundle_to(&built_app_path, &app_bundle_path)?;
    BuildCacheSlot {
        cache: &mut session.cache,
        cache_path: &session.cache_path,
        fingerprint: &session.fingerprint,
    }
    .record(app_name, &session.xcode.bundle_id, &app_bundle_path, target)?;
    let sim_out = if session.should_install {
        install_nitro_artifact(
            options,
            &session
                .installer(env)
                .with_cached_build(&session.fingerprint, options),
            &app_bundle_path,
            &session.xcode.bundle_id,
            &(target, session.sim_install.as_ref()),
            session.dev_server_url.as_deref(),
            before_launch,
        )?
    } else {
        SimLaunchOutcome::default()
    };
    if let Some(out_path) = &options.output {
        copy_app_bundle_to(&app_bundle_path, out_path)?;
    }
    timings.package = t_pkg.elapsed();
    Ok((app_bundle_path, rpath_audit, sim_out))
}

fn install_nitro_artifact(
    options: &RunIosOptions,
    installer: &XtoolInstallContext<'_>,
    app_bundle_path: &Path,
    bundle_id: &str,
    destination: &(LinuxBuildTarget, Option<&SimInstallTarget>),
    dev_server_url: Option<&str>,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<SimLaunchOutcome, XdevError> {
    let (target, sim_install) = *destination;
    if target.is_simulator() {
        let launch_args: Vec<String> = match dev_server_url {
            Some(url) => vec!["-NitroUIDevServerURL".to_owned(), url.to_owned()],
            None => Vec::new(),
        };
        return install_and_launch_on_simulator(
            sim_install,
            app_bundle_path,
            bundle_id,
            &launch_args,
            before_launch,
        );
    }
    let launch_args: Vec<&str> = match dev_server_url {
        Some(url) => vec!["-NitroUIDevServerURL", url],
        None => Vec::new(),
    };
    install_and_launch_app_in_context(
        installer,
        app_bundle_path,
        bundle_id,
        &options.device,
        &launch_args,
        before_launch,
    )?;
    Ok(SimLaunchOutcome::default())
}

fn compute_nitro_fingerprint(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    app_cfg: &NitroUiAppConfig,
    target: LinuxBuildTarget,
    packager_host: Option<String>,
    xtool_version: Option<&str>,
) -> Result<String, XdevError> {
    let fp_ctx = FingerprintContext {
        kind: ProjectKind::NitroUi,
        configuration: options.configuration,
        target_triple: target.is_simulator().then(|| target.triple().to_owned()),
        scheme: options.scheme.clone(),
        metro_port: Some(options.port),
        packager_host,
        bundler_policy: Some(options.bundler),
        swift_version: probe.swift_version.clone(),
        darwin_sdk_version: probe.darwin_sdk.as_ref().map(|s| s.sdk_version.clone()),
        xdev_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        xtool_version: xtool_version.map(str::to_owned),
        excluded_modules: Vec::new(),
        extra_native_dirs: vec![PathBuf::from(&app_cfg.ios.project)],
    };
    Ok(compute_native_fingerprint(&options.project_dir, &fp_ctx)?.sha256)
}

#[expect(
    clippy::too_many_arguments,
    reason = "verifies cached NitroUI .app bundle and routes simctl or USB install"
)]
fn reuse_cached_nitro_build(
    options: &RunIosOptions,
    hit: &CachedBuildEntry,
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    installer: XtoolInstallContext<'_>,
    dev_server_url: Option<&str>,
    should_install: bool,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<NitroUiBuildReport, XdevError> {
    let short_fp = hit.fingerprint.get(..8).unwrap_or(&hit.fingerprint);
    emit_build_phase(
        options.output_format,
        &format!("Reusing cached NitroUI build {} ({short_fp})", hit.app_name),
    );
    if target.is_simulator() {
        if dev_server_url.is_some() {
            strip_stale_nitro_hbc_in_app(&hit.app_bundle_path)?;
        }
        prepare_simulator_app_bundle(&hit.app_bundle_path, &hit.app_name, target, false)?;
    }
    let rpath_audit = verify_rpath_for_target(&hit.app_bundle_path, &hit.app_name, target)?;
    if let Some(out_path) = &options.output {
        copy_app_bundle_to(&hit.app_bundle_path, out_path)?;
    }
    let sim_out = if should_install {
        install_nitro_artifact(
            options,
            &installer.with_cached_build(&hit.fingerprint, options),
            &hit.app_bundle_path,
            &hit.bundle_identifier,
            &(target, sim_install),
            dev_server_url,
            before_launch,
        )?
    } else {
        SimLaunchOutcome::default()
    };
    Ok(NitroUiBuildReport {
        app_name: hit.app_name.clone(),
        bundle_identifier: hit.bundle_identifier.clone(),
        app_bundle_path: hit.app_bundle_path.clone(),
        fingerprint: hit.fingerprint.clone(),
        cache_hit: true,
        rpath_audit,
        target_triple: target.triple().to_owned(),
        simulator: target.is_simulator(),
        simulator_udid: sim_out.udid,
        simulator_name: sim_out.name,
        simulator_pid: sim_out.pid,
        installed: should_install,
    })
}

fn run_nitro_prepare(bun_bin: &Path, project_dir: &Path) -> Result<(), XdevError> {
    run_checked_cmd(bun_bin, &["run", "nitro-ui", "prepare"], project_dir, &[])
        .map_err(|err| err.with_hint("check that project dependencies include nitro-ui-cli and that `bun run nitro-ui prepare` succeeds in the application directory"))
}

#[derive(Debug, Clone)]
struct NitroXcodeMetadata {
    app_name: String,
    bundle_id: String,
    deployment_target: String,
    info_plist_rel: Option<String>,
    xcodeproj_dir: PathBuf,
    build_settings: BTreeMap<String, String>,
}

fn resolve_nitro_xcode_metadata(
    xcodeproj_path: &Path,
    cfg: &NitroUiAppConfig,
    configuration: BuildConfiguration,
) -> Result<NitroXcodeMetadata, XdevError> {
    let pbx_path = xcodeproj_path.join("project.pbxproj");
    let meta = read_pbxproj(&pbx_path)?;
    let chosen = meta
        .primary_ios_app_target(Some(cfg.ios.target.as_deref().unwrap_or(&cfg.ios.scheme)))
        .or_else(|| meta.primary_ios_app_target(None));
    let app_name = chosen.map_or_else(|| cfg.name.clone(), |t| t.name.clone());
    crate::build_common::validate_app_name(&app_name)?;
    let settings = chosen.and_then(|t| t.settings(configuration));
    let bundle_id = settings
        .and_then(|c| c.bundle_identifier.clone())
        .unwrap_or_else(|| format!("dev.stackflip.{}", cfg.name.to_ascii_lowercase()));
    let deployment_target = settings
        .and_then(|c| c.deployment_target.clone())
        .or_else(|| meta.project_deployment_target.clone())
        .unwrap_or_else(|| "16.0".to_owned());
    let info_plist_rel = settings.and_then(|c| c.info_plist_file.clone());
    let xcodeproj_dir = xcodeproj_path
        .parent()
        .map_or_else(PathBuf::new, Path::to_path_buf);
    let build_settings =
        chosen.map_or_default(|target| meta.merged_build_settings(target, configuration));
    Ok(NitroXcodeMetadata {
        app_name,
        bundle_id,
        deployment_target,
        info_plist_rel,
        xcodeproj_dir,
        build_settings,
    })
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn read_swift_quoted_literal(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    let mut idx = start;
    while bytes.get(idx).is_some_and(u8::is_ascii_whitespace) {
        idx += 1;
    }
    if bytes.get(idx).copied() != Some(b'"') {
        return None;
    }
    idx += 1;
    let mut out = String::new();
    while let Some(b) = bytes.get(idx).copied() {
        if b == b'\\' {
            let next = bytes.get(idx + 1).copied()?;
            out.push(char::from(next));
            idx += 2;
        } else if b == b'"' {
            return Some((out, idx + 1));
        } else {
            let ch = text.get(idx..)?.chars().next()?;
            out.push(ch);
            idx += ch.len_utf8();
        }
    }
    None
}

fn find_call_close_paren(text: &str, open_paren: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let limit = bytes.len().min(open_paren.saturating_add(512));
    let mut idx = open_paren + 1;
    let mut depth = 1u32;
    while idx < limit {
        let b = bytes.get(idx).copied()?;
        if b == b'"' {
            idx += 1;
            while idx < limit {
                match bytes.get(idx).copied() {
                    Some(b'\\') => idx += 2,
                    Some(b'"') => {
                        idx += 1;
                        break;
                    }
                    Some(_) => idx += 1,
                    None => return None,
                }
            }
            continue;
        }
        if b == b'(' {
            depth = depth.saturating_add(1);
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                return Some(idx);
            }
        }
        idx += 1;
    }
    None
}

fn extract_swift_call_arg(body: &str, label_colon: &str) -> Option<String> {
    let mut search_from = 0usize;
    while let Some(rel) = body.get(search_from..).and_then(|s| s.find(label_colon)) {
        let pos = search_from + rel;
        let boundary_ok = pos == 0
            || body
                .as_bytes()
                .get(pos - 1)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b',');
        if boundary_ok
            && let Some((val, _)) = read_swift_quoted_literal(body, pos + label_colon.len())
        {
            return Some(val);
        }
        search_from = pos + label_colon.len();
    }
    None
}

fn collect_manifest_calls<'a>(text: &'a str, marker: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut from = 0usize;
    while out.len() < MAX_NITRO_APP_DEPS
        && let Some(rel) = text.get(from..).and_then(|s| s.find(marker))
    {
        let open_paren = from + rel + marker.len() - 1;
        let Some(close_paren) = find_call_close_paren(text, open_paren) else {
            from = open_paren + 1;
            continue;
        };
        if let Some(inner) = text.get(open_paren + 1..close_paren) {
            out.push(inner);
        }
        from = close_paren + 1;
    }
    out
}

/// Parses `.package(path: ...)` and `.product(name: ..., package: ...)` entries from
/// `.nitro/app/Package.swift` so wrapper targets can import generated NitroUI modules directly.
#[must_use]
pub fn parse_nitro_app_local_products(
    manifest_text: &str,
    nitro_app_dir: &Path,
) -> Vec<NitroLocalProduct> {
    let mut packages: BTreeMap<String, PathBuf> = BTreeMap::new();
    for call_body in collect_manifest_calls(manifest_text, ".package(") {
        let Some(rel) = extract_swift_call_arg(call_body, "path:") else {
            continue;
        };
        let joined = nitro_app_dir.join(&rel);
        let abs = std::path::absolute(&joined).unwrap_or(joined);
        let resolved = fs::canonicalize(&abs).unwrap_or_else(|_| normalize_lexical(&abs));
        if resolved.join("Package.swift").is_file()
            && let Some(pkg_name) = resolved.file_name().and_then(|s| s.to_str())
        {
            packages.insert(pkg_name.to_owned(), resolved);
        }
    }

    let mut products = Vec::new();
    let mut seen = BTreeSet::new();
    for call_body in collect_manifest_calls(manifest_text, ".product(") {
        let Some(product_name) = extract_swift_call_arg(call_body, "name:") else {
            continue;
        };
        let Some(package_name) = extract_swift_call_arg(call_body, "package:") else {
            continue;
        };
        if let Some(pkg_path) = packages.get(&package_name)
            && seen.insert((product_name.clone(), package_name.clone()))
        {
            products.push(NitroLocalProduct {
                product_name,
                package_name,
                package_path: pkg_path.clone(),
            });
        }
    }
    products
}

fn resolve_nitro_deps(project_dir: &Path) -> Result<(PathBuf, Vec<NitroLocalProduct>), XdevError> {
    let nitro_app_pkg = project_dir.join(".nitro/app");
    let manifest_path = nitro_app_pkg.join("Package.swift");
    if !manifest_path.is_file() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "missing generated NitroUI Swift package at {}",
                nitro_app_pkg.display()
            ),
        )
        .with_hint("run `bun run nitro-ui prepare` inside the NitroUI project first"));
    }
    let manifest_text =
        fs::read_to_string(&manifest_path).map_err(|err| XdevError::io(&manifest_path, &err))?;
    let mut products = parse_nitro_app_local_products(&manifest_text, &nitro_app_pkg);
    let mut seen: BTreeSet<(String, String)> = products
        .iter()
        .map(|p| (p.product_name.clone(), p.package_name.clone()))
        .collect();

    for (product_name, pkg_dir) in [
        ("NitroUIRuntime", "nitro-ui-runtime"),
        ("NitroUIDev", "nitro-ui-dev"),
    ] {
        let pkg_path = project_dir.join(".nitro/native").join(pkg_dir);
        if pkg_path.join("Package.swift").is_file()
            && seen.insert((product_name.to_owned(), pkg_dir.to_owned()))
        {
            products.push(NitroLocalProduct {
                product_name: product_name.to_owned(),
                package_name: pkg_dir.to_owned(),
                package_path: pkg_path,
            });
        }
    }
    Ok((nitro_app_pkg, products))
}

#[cfg(test)]
fn stage_nitro_wrapper_package(
    build_root: &SafeOutputRoot,
    project_dir: &Path,
    xcode: &NitroXcodeMetadata,
    target: LinuxBuildTarget,
    port: u16,
    resources: &[String],
) -> Result<(), XdevError> {
    stage_nitro_wrapper_package_with_sdk(
        build_root,
        project_dir,
        xcode,
        target,
        port,
        resources,
        None,
    )
}

fn stage_nitro_wrapper_package_with_sdk(
    build_root: &SafeOutputRoot,
    project_dir: &Path,
    xcode: &NitroXcodeMetadata,
    target: LinuxBuildTarget,
    port: u16,
    resources: &[String],
    sdk_version: Option<&str>,
) -> Result<(), XdevError> {
    let (nitro_app_pkg, local_products) = resolve_nitro_deps(project_dir)?;
    let has_dev_pkg = local_products
        .iter()
        .any(|p| p.package_name == "nitro-ui-dev" || p.product_name == "NitroUIDev");
    let linker_flags =
        nitro_wrapper_linker_flags(build_root, &xcode.app_name, &xcode.bundle_id, target)?;
    let pkg_swift = render_nitro_ui_wrapper_package_with_products(
        &xcode.app_name,
        &xcode.deployment_target,
        &nitro_app_pkg,
        &local_products,
        &linker_flags,
    );
    build_root.write_if_changed(
        &build_root.path().join("Package.swift"),
        pkg_swift.as_bytes(),
    )?;
    stage_nitro_app_delegate(
        build_root,
        project_dir,
        Some(&xcode.xcodeproj_dir),
        &xcode.app_name,
        xcode.info_plist_rel.as_deref(),
        has_dev_pkg,
    )?;
    let info_path = stage_nitro_info_plist(
        build_root,
        project_dir,
        xcode,
        port,
        target.is_simulator(),
        sdk_version,
    )?;
    let mut all_resources = resources.to_vec();
    all_resources.extend(stage_nitro_storyboards(
        build_root,
        project_dir,
        Some(&xcode.xcodeproj_dir),
        &xcode.app_name,
        xcode.info_plist_rel.as_deref(),
    )?);

    let yml = render_xtool_yml(&xcode.bundle_id, info_path, None, &all_resources);
    build_root.write_if_changed(&build_root.path().join("xtool.yml"), yml.as_bytes())?;
    Ok(())
}

fn nitro_wrapper_linker_flags(
    build_root: &SafeOutputRoot,
    app_name: &str,
    bundle_id: &str,
    target: LinuxBuildTarget,
) -> Result<Vec<String>, XdevError> {
    let mut flags = vec!["-Xlinker".to_owned(), "-ObjC".to_owned()];
    if target.is_simulator() {
        flags.extend(simulator_app_linker_flags(build_root, app_name, bundle_id)?);
    }
    Ok(flags)
}

pub(crate) fn shell_single_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

fn prepare_nitro_swift_path_cached(
    build_root: &SafeOutputRoot,
    swift_bin: &Path,
    swift_cpp_include: Option<&Path>,
    existing_path: &str,
    xdev_exe: Option<&Path>,
    darwin_sdk_root: Option<&Path>,
    cache_base: Option<&Path>,
) -> Result<String, XdevError> {
    crate::darwin_tools::build_swift_tool_path_with_options(
        build_root,
        &crate::darwin_tools::SwiftToolPathOptions {
            swift_bin,
            existing_path,
            xdev_exe,
            darwin_sdk_root,
            swift_cpp_include,
            swift_objc_guard_dir: None,
            wrapper_subdir: "nitro-ui",
            cache_base,
        },
    )
}

#[cfg(test)]
fn prepare_nitro_swift_path(
    build_root: &SafeOutputRoot,
    swift_bin: &Path,
    swift_cpp_include: Option<&Path>,
    existing_path: &str,
    xdev_exe: Option<&Path>,
    darwin_sdk_root: Option<&Path>,
) -> Result<String, XdevError> {
    prepare_nitro_swift_path_cached(
        build_root,
        swift_bin,
        swift_cpp_include,
        existing_path,
        xdev_exe,
        darwin_sdk_root,
        None,
    )
}

pub(crate) fn write_executable_shim(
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

fn swift_module_name(app_name: &str) -> String {
    let sanitized: String = app_name
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .collect();
    if sanitized.is_empty() {
        return "App".to_owned();
    }
    if sanitized.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return format!("_{sanitized}");
    }
    sanitized
}

fn copy_nitro_swift_sources(
    build_root: &SafeOutputRoot,
    source_dir: &Path,
    app_name: &str,
) -> Result<(), XdevError> {
    let entries = fs::read_dir(source_dir).map_err(|err| XdevError::io(source_dir, &err))?;
    let mut files = Vec::new();
    for entry_res in entries {
        let entry = entry_res.map_err(|err| XdevError::io(source_dir, &err))?;
        let path = entry.path();
        let is_regular = fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file());
        let is_swift = path.extension().and_then(|ext| ext.to_str()) == Some("swift");
        if is_regular && is_swift {
            files.push(path);
        }
    }
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    for src in files {
        let Some(name) = src.file_name() else {
            continue;
        };
        let bytes = fs::read(&src).map_err(|err| XdevError::io(&src, &err))?;
        let dst = build_root.path().join("Sources").join(app_name).join(name);
        build_root.write_regenerable_if_changed(&dst, &bytes)?;
    }
    Ok(())
}

fn find_nitro_ios_source_dir(
    project_dir: &Path,
    xcodeproj_dir: Option<&Path>,
    app_name: &str,
    info_plist_rel: Option<&str>,
) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(info_rel) = info_plist_rel
        && let Some(parent) = Path::new(info_rel).parent()
        && !parent.as_os_str().is_empty()
    {
        if let Some(xdir) = xcodeproj_dir {
            candidates.push(xdir.join(parent).join("AppDelegate.swift"));
        }
        candidates.push(project_dir.join(parent).join("AppDelegate.swift"));
    }
    if let Some(xdir) = xcodeproj_dir {
        candidates.push(xdir.join(app_name).join("AppDelegate.swift"));
    }
    candidates.extend([
        project_dir
            .join("ios")
            .join(app_name)
            .join("AppDelegate.swift"),
        project_dir.join("node_modules/nitro-ui-cli/ios/NitroUI/AppDelegate.swift"),
        project_dir.join("../../packages/nitro-ui-cli/ios/NitroUI/AppDelegate.swift"),
    ]);
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

fn safe_resource_stem(path: &Path) -> Option<&str> {
    let stem = path.file_stem()?.to_str()?.trim();
    let valid = !stem.is_empty()
        && !stem.starts_with('.')
        && !stem.contains("..")
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    valid.then_some(stem)
}

fn stage_nitro_storyboards(
    build_root: &SafeOutputRoot,
    project_dir: &Path,
    xcodeproj_dir: Option<&Path>,
    app_name: &str,
    info_plist_rel: Option<&str>,
) -> Result<Vec<String>, XdevError> {
    let Some(source_dir) =
        find_nitro_ios_source_dir(project_dir, xcodeproj_dir, app_name, info_plist_rel)
    else {
        return Ok(Vec::new());
    };
    let entries = fs::read_dir(&source_dir).map_err(|err| XdevError::io(&source_dir, &err))?;
    let mut files = Vec::new();
    for entry_res in entries {
        let entry = entry_res.map_err(|err| XdevError::io(&source_dir, &err))?;
        let path = entry.path();
        let is_regular = fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file());
        let is_storyboard = path.extension().and_then(|ext| ext.to_str()) == Some("storyboard");
        if is_regular && is_storyboard {
            files.push(path);
        }
    }
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

    let mut staged = Vec::new();
    for src in files {
        let Some(stem) = safe_resource_stem(&src) else {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!("unsafe storyboard filename: {}", src.display()),
            ));
        };
        let raw = fs::read(&src).map_err(|err| XdevError::io(&src, &err))?;
        let xml = String::from_utf8_lossy(&raw);
        let rel_dir = format!("Resources/{stem}.storyboardc");
        compile_launch_storyboard_to_dir(&xml, build_root, Path::new(&rel_dir))?;
        staged.push(rel_dir);
    }
    Ok(staged)
}

fn stage_nitro_app_delegate(
    build_root: &SafeOutputRoot,
    project_dir: &Path,
    xcodeproj_dir: Option<&Path>,
    app_name: &str,
    info_plist_rel: Option<&str>,
    has_dev_pkg: bool,
) -> Result<(), XdevError> {
    reset_generated(build_root, "Sources")?;
    if let Some(source_dir) =
        find_nitro_ios_source_dir(project_dir, xcodeproj_dir, app_name, info_plist_rel)
    {
        return copy_nitro_swift_sources(build_root, &source_dir, app_name);
    }

    let bytes = if has_dev_pkg {
        DEFAULT_NITRO_APP_DELEGATE_DEV.as_bytes()
    } else {
        DEFAULT_NITRO_APP_DELEGATE_PROD.as_bytes()
    };
    let dst = build_root
        .path()
        .join("Sources")
        .join(app_name)
        .join("AppDelegate.swift");
    build_root.write_regenerable_if_changed(&dst, bytes)?;
    Ok(())
}

fn resolve_info_plist_source(
    project_dir: &Path,
    xcodeproj_dir: &Path,
    rel: &str,
) -> Option<PathBuf> {
    let xproj_candidate = xcodeproj_dir.join(rel);
    if xproj_candidate.is_file() {
        return Some(xproj_candidate);
    }
    let proj_candidate = project_dir.join(rel);
    proj_candidate.is_file().then_some(proj_candidate)
}

fn stage_nitro_info_plist(
    build_root: &SafeOutputRoot,
    project_dir: &Path,
    xcode: &NitroXcodeMetadata,
    port: u16,
    is_simulator: bool,
    sdk_version: Option<&str>,
) -> Result<Option<&'static str>, XdevError> {
    let Some(rel) = xcode.info_plist_rel.as_deref() else {
        return Ok(None);
    };
    let Some(src) = resolve_info_plist_source(project_dir, &xcode.xcodeproj_dir, rel) else {
        return Ok(None);
    };
    let raw = fs::read(&src).map_err(|err| XdevError::io(&src, &err))?;
    let mut vars = BTreeMap::new();
    for (key, raw_val) in &xcode.build_settings {
        let expanded = raw_val
            .replace("$(TARGET_NAME)", &xcode.app_name)
            .replace("$(PRODUCT_NAME)", &xcode.app_name);
        if !expanded.contains("$(") {
            vars.insert(key.clone(), expanded);
        }
    }
    vars.insert("TARGET_NAME".to_owned(), xcode.app_name.clone());
    vars.insert("DEVELOPMENT_LANGUAGE".to_owned(), "en".to_owned());
    vars.insert("EXECUTABLE_NAME".to_owned(), xcode.app_name.clone());
    vars.insert(
        "PRODUCT_MODULE_NAME".to_owned(),
        swift_module_name(&xcode.app_name),
    );
    vars.insert(
        "PRODUCT_BUNDLE_IDENTIFIER".to_owned(),
        xcode.bundle_id.clone(),
    );
    vars.insert("PRODUCT_NAME".to_owned(), xcode.app_name.clone());
    vars.insert("PRODUCT_BUNDLE_PACKAGE_TYPE".to_owned(), "APPL".to_owned());
    vars.insert("RCT_METRO_PORT".to_owned(), port.to_string());
    let mut expanded = prepare_ios_info_plist(&raw, &vars, &[1, 2])?;
    if let Some(ver) = sdk_version {
        expanded = stamp_ios_sdk_info_plist(&expanded, ver, is_simulator)?;
    }
    build_root.write_if_changed(&build_root.path().join("Info.plist"), &expanded)?;
    Ok(Some("Info.plist"))
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;
    use xdev_core::model::OutputFormat;

    use xdev_core::model::{DeviceSelector, InstallPolicy};

    use super::*;

    #[cfg(unix)]
    #[test]
    fn failed_nitro_prepare_explains_cli_prerequisite() {
        let dir = TempDir::new().unwrap();
        let err = run_nitro_prepare(Path::new("/bin/false"), dir.path()).unwrap_err();
        assert!(err.hint().unwrap().contains("nitro-ui prepare"));
        assert!(!dir.path().join("node_modules").exists());
    }

    #[test]
    fn parses_nitro_ui_app_json_and_renders_swiftpm_wrapper() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("app.json"),
            r#"{
                "name": "NitroUIExample",
                "ios": {
                    "project": "NitroUI Example.xcodeproj",
                    "scheme": "NitroUI Example"
                }
            }"#,
        )
        .unwrap();

        let cfg = read_nitro_ui_app_config(dir.path()).unwrap();
        assert_eq!(cfg.name, "NitroUIExample");
        assert_eq!(cfg.entry, "src/index.tsx");
        assert_eq!(cfg.ios.project, "NitroUI Example.xcodeproj");
        assert_eq!(cfg.ios.scheme, "NitroUI Example");

        let pkg = render_nitro_ui_wrapper_package(
            "NitroUIExample",
            "16.0",
            Path::new("/app/.nitro/app"),
            Some(Path::new("/app/.nitro/native/nitro-ui-runtime")),
            Some(Path::new("/app/.nitro/native/nitro-ui-dev")),
        );
        assert!(pkg.contains("swift-tools-version: 6.2"));
        assert!(pkg.contains("NitroUIApp"));
        assert!(pkg.contains("NitroUIRuntime"));
        assert!(pkg.contains("NitroUIDev"));
        assert!(pkg.contains(".interoperabilityMode(.Cxx)"));
        assert!(pkg.contains("cxxLanguageStandard: .cxx20"));
    }

    #[test]
    fn stages_nitro_wrapper_with_app_delegate_and_optional_dev() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(proj.join(".nitro/app")).unwrap();
        fs::write(proj.join(".nitro/app/Package.swift"), "// stub").unwrap();
        fs::create_dir_all(proj.join(".nitro/native/nitro-ui-runtime")).unwrap();
        fs::write(
            proj.join(".nitro/native/nitro-ui-runtime/Package.swift"),
            "// stub",
        )
        .unwrap();

        let wrapper = SafeOutputRoot::open_or_create(&dir.path().join("out")).unwrap();
        let xcode = NitroXcodeMetadata {
            app_name: "MyNitroApp".to_owned(),
            bundle_id: "dev.stackflip.nitro".to_owned(),
            deployment_target: "16.0".to_owned(),
            info_plist_rel: None,
            xcodeproj_dir: proj.clone(),
            build_settings: BTreeMap::new(),
        };
        stage_nitro_wrapper_package(
            &wrapper,
            &proj,
            &xcode,
            LinuxBuildTarget::DeviceArm64,
            8081,
            &["Resources/main.hbc".to_owned()],
        )
        .unwrap();

        let app_del =
            fs::read_to_string(wrapper.path().join("Sources/MyNitroApp/AppDelegate.swift"))
                .unwrap();
        assert!(app_del.contains("@main"));
        assert!(app_del.contains("nitroUIRegisterAppModules()"));
        assert!(!app_del.contains("registerDevLoader"));

        let xtool_yml = fs::read_to_string(wrapper.path().join("xtool.yml")).unwrap();
        assert!(xtool_yml.contains("Resources/main.hbc"));
    }

    #[test]
    fn rejects_invalid_nitro_ui_app_json() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("app.json"), "{ bad json").unwrap();
        assert_eq!(
            read_nitro_ui_app_config(dir.path()).unwrap_err().code(),
            ErrorCode::InvalidManifest
        );
    }

    #[test]
    fn nitro_wrapper_supports_adhoc_codesign_and_strips_stale_hbc_in_debug() {
        let dir = TempDir::new().unwrap();
        let pkg = render_nitro_ui_wrapper_package_with_linker_flags(
            "NitroUIExample",
            "16.0",
            Path::new("/app/.nitro/app"),
            None,
            None,
            &["-Xlinker".to_owned(), "-adhoc_codesign".to_owned()],
        );
        assert!(
            pkg.contains("linkerSettings: [.unsafeFlags([\"-Xlinker\", \"-adhoc_codesign\"])]")
        );

        let wrapper = SafeOutputRoot::open_or_create(&dir.path().join("wrapper")).unwrap();
        fs::create_dir_all(wrapper.path().join("Resources")).unwrap();
        fs::write(wrapper.path().join("Resources/main.hbc"), b"stale").unwrap();
        let app_dir = wrapper.path().join("xtool/Demo.app");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("main.hbc"), b"stale-app-hbc").unwrap();

        let opts = RunIosOptions {
            project_dir: dir.path().to_path_buf(),
            configuration: BuildConfiguration::Debug,
            device: DeviceSelector::Auto,
            port: 8081,
            scheme: None,
            binary: None,
            output: None,
            build_dir: None,
            dev_client_ipa: None,
            build_cache: xdev_core::model::BuildCachePolicy::Reuse,
            install: InstallPolicy::Install,
            bundler: BundlerPolicy::Start,
            rebundle: xdev_core::model::RebundlePolicy::Default,
            simulator: true,
            sim_os: None,
            sim_arch: None,
            skip_preflight: false,
            output_format: OutputFormat::Json,
        };
        let staged = prepare_nitro_runtime_resources(
            &opts,
            &wrapper,
            Path::new("/nonexistent/bun"),
            &EnvSnapshot::default(),
        )
        .unwrap();
        assert_eq!(staged, Vec::<String>::new());
        assert!(!wrapper.path().join("Resources/main.hbc").exists());

        strip_stale_nitro_hbc_in_app(&app_dir).unwrap();
        assert!(!app_dir.join("main.hbc").exists());
    }

    #[test]
    fn prepares_nitro_swift_shim_injecting_bridging_include() {
        let dir = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let bin_dir = dir.path().join("swift-bin");
        let inc_dir = dir.path().join("swift include");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&inc_dir).unwrap();
        let mock_swift = bin_dir.join("swift");
        let log_file = dir.path().join("swift.args");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\n",
            shell_single_quote(&log_file.to_string_lossy())
        );
        fs::write(&mock_swift, script).unwrap();
        #[cfg(unix)]
        {
            crate::test_support::make_executable(&mock_swift).unwrap();
        }

        let no_inc =
            prepare_nitro_swift_path(&root, &mock_swift, None, "/usr/bin", None, None).unwrap();
        assert_eq!(no_inc, format!("{}:/usr/bin", bin_dir.display()));
        assert!(!root.path().join("shims/nitro-ui/swift").exists());

        let with_inc =
            prepare_nitro_swift_path(&root, &mock_swift, Some(&inc_dir), "/usr/bin", None, None)
                .unwrap();
        let shim_dir = root.path().join("shims/nitro-ui");
        assert!(with_inc.starts_with(&format!("{}:", shim_dir.display())));
        let shim = shim_dir.join("swift");
        let build_shim = shim_dir.join("swift-build");
        assert!(shim.is_file() && build_shim.is_file());

        #[cfg(unix)]
        {
            use std::process::Command;
            crate::test_support::prepare_generated_shim(&shim).unwrap();
            crate::test_support::prepare_generated_shim(&build_shim).unwrap();
            assert!(
                Command::new(&shim)
                    .arg("--version")
                    .status()
                    .unwrap()
                    .success()
            );
            let b = Command::new(&shim)
                .args(["build", "-c", "debug"])
                .status()
                .unwrap();
            assert!(b.success());
            let sb = Command::new(&build_shim)
                .args(["-c", "release"])
                .status()
                .unwrap();
            assert!(sb.success());
            let logged = fs::read_to_string(&log_file).unwrap();
            let lines: Vec<&str> = logged.lines().collect();
            let inc_str = format!("-I{}", inc_dir.display());
            assert_eq!(lines[0], "--version");
            assert!(lines[1].starts_with("build -Xcc ") && lines[1].contains(&inc_str));
            assert!(lines[1].contains("-Xswiftc -Xcc -Xswiftc") && lines[1].ends_with("-c debug"));
            assert!(lines[2].starts_with("build -Xcc ") && lines[2].ends_with("-c release"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn prepares_nitro_swift_shim_redirects_extra_platforms_when_set() {
        use std::process::Command;

        let dir = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let bin_dir = dir.path().join("swift-bin");
        let inc_dir = dir.path().join("swift include");
        let fake_sdk = dir.path().join("sdk");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&inc_dir).unwrap();
        fs::create_dir_all(fake_sdk.join("Developer/Platforms/iPhoneOS.platform")).unwrap();
        let env_log = dir.path().join("swift-overlay.log");
        let mock_swift = bin_dir.join("swift-overlay");
        fs::write(
            &mock_swift,
            format!(
                "#!/bin/sh\nprintf '%s|%s\\n' \"${{XCODE_EXTRA_PLATFORM_FOLDERS:-}}\" \"$*\" >> {}\n",
                shell_single_quote(&env_log.to_string_lossy())
            ),
        )
        .unwrap();
        crate::test_support::make_executable(&mock_swift).unwrap();

        let fake_xdev = dir.path().join("xdev-bin");
        prepare_nitro_swift_path(
            &root,
            &mock_swift,
            Some(&inc_dir),
            "/usr/bin",
            Some(&fake_xdev),
            Some(&fake_sdk),
        )
        .unwrap();
        let shim = root.path().join("shims/nitro-ui/swift");
        crate::test_support::prepare_generated_shim(&shim).unwrap();
        assert!(
            Command::new(&shim)
                .env_remove("XCODE_EXTRA_PLATFORM_FOLDERS")
                .args(["--version"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new(&shim)
                .env("XCODE_EXTRA_PLATFORM_FOLDERS", "/orig/platforms")
                .args(["build", "-c", "debug"])
                .status()
                .unwrap()
                .success()
        );
        let overlay_logged = fs::read_to_string(&env_log).unwrap();
        let overlay_lines: Vec<&str> = overlay_logged.lines().collect();
        assert_eq!(overlay_lines[0], "|--version");
        assert!(overlay_lines[1].starts_with(&format!(
            "{}|build -Xcc ",
            root.path()
                .join("shims/darwin-overlay/Developer/Platforms")
                .display()
        )));
    }

    #[test]
    fn stages_nitro_sibling_swift_files_and_sanitizes_module_name() {
        assert_eq!(swift_module_name("NitroUI Example"), "NitroUI_Example");
        assert_eq!(swift_module_name("NitroUIExample"), "NitroUIExample");
        assert_eq!(swift_module_name("123App"), "_123App");
        assert_eq!(swift_module_name(""), "App");

        let dir = TempDir::new().unwrap();
        let flags = |target| {
            let root = SafeOutputRoot::open_or_create(&dir.path().join("flags")).unwrap();
            nitro_wrapper_linker_flags(&root, "NitroUI Example", "dev.demo.nitro", target).unwrap()
        };
        assert_eq!(flags(LinuxBuildTarget::DeviceArm64), ["-Xlinker", "-ObjC"]);
        let simulator = flags(LinuxBuildTarget::SimulatorX86_64);
        assert_eq!(
            simulator[..4],
            ["-Xlinker", "-ObjC", "-Xlinker", "-adhoc_codesign"]
        );
        assert_eq!(simulator[5], "-sectcreate");
        let proj = dir.path().join("proj");
        let app_src = proj.join("NitroUI Example");
        fs::create_dir_all(proj.join(".nitro/app")).unwrap();
        fs::write(proj.join(".nitro/app/Package.swift"), "// stub").unwrap();
        fs::create_dir_all(&app_src).unwrap();
        fs::write(app_src.join("AppDelegate.swift"), "// app delegate").unwrap();
        fs::write(app_src.join("SceneDelegate.swift"), "// scene delegate").unwrap();
        fs::write(app_src.join("Helper.swift"), "// helper").unwrap();
        fs::write(app_src.join("Notes.txt"), "skip me").unwrap();
        fs::write(
            app_src.join("Info.plist"),
            "<plist version=\"1.0\"><dict><key>Del</key><string>$(PRODUCT_MODULE_NAME).SceneDelegate</string></dict></plist>",
        )
        .unwrap();

        let wrapper = SafeOutputRoot::open_or_create(&dir.path().join("out")).unwrap();
        fs::create_dir_all(wrapper.path().join("Sources/NitroUI Example")).unwrap();
        fs::write(
            wrapper.path().join("Sources/NitroUI Example/Stale.swift"),
            "x",
        )
        .unwrap();

        let xcode = NitroXcodeMetadata {
            app_name: "NitroUI Example".to_owned(),
            bundle_id: "com.example.NitroUI".to_owned(),
            deployment_target: "16.0".to_owned(),
            info_plist_rel: Some("NitroUI Example/Info.plist".to_owned()),
            xcodeproj_dir: proj.clone(),
            build_settings: BTreeMap::new(),
        };
        stage_nitro_wrapper_package(
            &wrapper,
            &proj,
            &xcode,
            LinuxBuildTarget::DeviceArm64,
            8081,
            &[],
        )
        .unwrap();

        let staged_src = wrapper.path().join("Sources/NitroUI Example");
        assert!(staged_src.join("AppDelegate.swift").is_file());
        assert!(staged_src.join("SceneDelegate.swift").is_file());
        assert!(staged_src.join("Helper.swift").is_file());
        assert!(!staged_src.join("Notes.txt").exists());
        assert!(!staged_src.join("Stale.swift").exists());
        let plist = fs::read_to_string(wrapper.path().join("Info.plist")).unwrap();
        assert!(plist.contains("NitroUI_Example.SceneDelegate"));
        let pkg = fs::read_to_string(wrapper.path().join("Package.swift")).unwrap();
        assert!(pkg.contains("linkerSettings: [.unsafeFlags([\"-Xlinker\", \"-ObjC\"])]"));
    }

    #[cfg(unix)]
    #[test]
    fn prepare_nitro_runtime_resources_passes_asset_catalog() {
        let dir = TempDir::new().unwrap();
        let wrapper = SafeOutputRoot::open_or_create(&dir.path().join("wrapper")).unwrap();
        let bun = dir.path().join("bun");
        let args_log = dir.path().join("bun.args");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nout=''\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = \"--output\" ]; then out=\"$2\"; shift 2; continue; fi\n  shift\ndone\nmkdir -p \"$(dirname \"$out\")\"\nprintf 'hbc' > \"$out\"\n",
            shell_single_quote(&args_log.to_string_lossy())
        );
        fs::write(&bun, script).unwrap();
        crate::test_support::make_executable(&bun).unwrap();

        let mut opts = RunIosOptions {
            project_dir: dir.path().to_path_buf(),
            configuration: BuildConfiguration::Debug,
            device: DeviceSelector::Auto,
            port: 8081,
            scheme: None,
            binary: None,
            output: None,
            build_dir: None,
            dev_client_ipa: None,
            build_cache: xdev_core::model::BuildCachePolicy::Reuse,
            install: InstallPolicy::Install,
            bundler: BundlerPolicy::Skip,
            rebundle: xdev_core::model::RebundlePolicy::Default,
            simulator: false,
            sim_os: None,
            sim_arch: None,
            skip_preflight: false,
            output_format: OutputFormat::Json,
        };
        assert_eq!(
            prepare_nitro_runtime_resources(&opts, &wrapper, &bun, &EnvSnapshot::default())
                .unwrap(),
            vec!["Resources/main.hbc".to_owned()]
        );
        opts.configuration = BuildConfiguration::Release;
        opts.bundler = BundlerPolicy::Start;
        assert_eq!(
            prepare_nitro_runtime_resources(&opts, &wrapper, &bun, &EnvSnapshot::default())
                .unwrap(),
            vec!["Resources/main.hbc".to_owned()]
        );

        let logged = fs::read_to_string(&args_log).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        let cat = wrapper.path().join("Assets/NitroUIImages.xcassets");
        let cat_arg = format!("--asset-catalog {}", cat.display());
        assert!(lines[0].contains(&cat_arg) && !lines[0].contains("--release"));
        assert!(lines[1].contains(&cat_arg) && lines[1].contains("--release"));
    }

    #[test]
    fn stages_and_compiles_nitro_launch_storyboard_into_resources() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("proj");
        let app_src = proj.join("NitroUI Example");
        fs::create_dir_all(proj.join(".nitro/app")).unwrap();
        fs::write(proj.join(".nitro/app/Package.swift"), "// stub").unwrap();
        fs::create_dir_all(&app_src).unwrap();
        fs::write(app_src.join("AppDelegate.swift"), "// app delegate").unwrap();
        fs::write(
            app_src.join("Info.plist"),
            "<plist version=\"1.0\"><dict/></plist>",
        )
        .unwrap();
        fs::write(
            app_src.join("launch_screen.storyboard"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.Storyboard.XIB" initialViewController="splash-controller">
  <scenes><scene><objects>
    <viewController id="splash-controller">
      <view key="view" id="splash-view"><rect key="frame" x="0.0" y="0.0" width="393" height="852"/></view>
    </viewController>
  </objects></scene></scenes>
</document>"#,
        )
        .unwrap();

        let wrapper = SafeOutputRoot::open_or_create(&dir.path().join("out")).unwrap();
        let xcode = NitroXcodeMetadata {
            app_name: "NitroUI Example".to_owned(),
            bundle_id: "com.example.NitroUI".to_owned(),
            deployment_target: "16.0".to_owned(),
            info_plist_rel: Some("NitroUI Example/Info.plist".to_owned()),
            xcodeproj_dir: proj.clone(),
            build_settings: BTreeMap::new(),
        };
        stage_nitro_wrapper_package(
            &wrapper,
            &proj,
            &xcode,
            LinuxBuildTarget::DeviceArm64,
            8081,
            &["Resources/main.hbc".to_owned()],
        )
        .unwrap();

        let compiled = wrapper.path().join("Resources/launch_screen.storyboardc");
        assert!(compiled.join("Info.plist").is_file());
        assert!(
            compiled
                .join("UIViewController-splash-controller.nib")
                .is_file()
        );
        assert!(
            compiled
                .join("splash-controller-view-splash-view.nib")
                .is_file()
        );

        let yml = fs::read_to_string(wrapper.path().join("xtool.yml")).unwrap();
        assert!(yml.contains("\"Resources/main.hbc\""));
        assert!(yml.contains("\"Resources/launch_screen.storyboardc\""));
    }

    #[cfg(unix)]
    #[test]
    fn stages_nitro_asset_catalog_pngs_and_svg_rasterization() {
        let dir = TempDir::new().unwrap();
        let wrapper = SafeOutputRoot::open_or_create(&dir.path().join("wrapper")).unwrap();
        let xcassets = wrapper.path().join("Assets/NitroUIImages.xcassets");
        let svg_set = xcassets.join("nitro_image_svg.imageset");
        let png_set = xcassets.join("nitro_image_png.imageset");
        fs::create_dir_all(&svg_set).unwrap();
        fs::create_dir_all(&png_set).unwrap();
        fs::write(svg_set.join("image.svg"), "<svg/>").unwrap();
        fs::write(png_set.join("image@1x.png"), b"png1").unwrap();
        fs::write(png_set.join("image@2x.png"), b"png2").unwrap();
        fs::write(png_set.join("image@3x.png"), b"png3").unwrap();

        let bin_dir = dir.path().join("bin");
        let log_file = dir.path().join("convert.args");
        fs::create_dir_all(&bin_dir).unwrap();
        let convert = bin_dir.join("convert");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nlast=''\nfor arg in \"$@\"; do last=\"$arg\"; done\nmkdir -p \"$(dirname \"$last\")\"\nprintf 'png-out' > \"$last\"\n",
            shell_single_quote(&log_file.to_string_lossy())
        );
        fs::write(&convert, script).unwrap();
        crate::test_support::make_executable(&convert).unwrap();

        let env_with_convert = EnvSnapshot {
            path: bin_dir.to_string_lossy().into_owned(),
            ..EnvSnapshot::default()
        };
        let staged =
            stage_nitro_asset_catalog_images(&xcassets, &wrapper, &env_with_convert).unwrap();
        assert_eq!(
            staged,
            vec![
                "Resources/nitro_image_png.png",
                "Resources/nitro_image_png@2x.png",
                "Resources/nitro_image_png@3x.png",
                "Resources/nitro_image_svg.png",
                "Resources/nitro_image_svg@2x.png",
                "Resources/nitro_image_svg@3x.png",
            ]
        );
        assert_eq!(
            fs::read(wrapper.path().join("Resources/nitro_image_png@2x.png")).unwrap(),
            b"png2"
        );
        let mut files: Vec<_> = fs::read_dir(wrapper.path().join("Resources"))
            .unwrap()
            .map(|entry| format!("Resources/{}", entry.unwrap().file_name().display()))
            .collect();
        files.sort();
        assert_eq!(files, staged);
        let calls = fs::read_to_string(&log_file).unwrap();
        assert!(calls.contains("-background none -density 96"));
        assert!(calls.contains("-background none -density 192"));
        assert!(calls.contains("-background none -density 288"));

        let fallback_wrapper =
            SafeOutputRoot::open_or_create(&dir.path().join("fallback")).unwrap();
        let empty_env = EnvSnapshot::default();
        let fallback_staged =
            stage_nitro_asset_catalog_images(&xcassets, &fallback_wrapper, &empty_env).unwrap();
        assert!(fallback_staged.contains(&"Resources/nitro_image_svg.png".to_owned()));
        assert_eq!(
            fs::read(
                fallback_wrapper
                    .path()
                    .join("Resources/nitro_image_svg.png")
            )
            .unwrap(),
            FALLBACK_TRANSPARENT_1X1_PNG
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepare_nitro_runtime_resources_stages_debug_asset_catalog_without_main_hbc() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        fs::write(proj.join("app.json"), r#"{"name":"Demo"}"#).unwrap();

        let wrapper = SafeOutputRoot::open_or_create(&dir.path().join("wrapper")).unwrap();
        let bun = dir.path().join("bun");
        let script = r#"#!/bin/sh
out=''
cat_dir=''
while [ "$#" -gt 0 ]; do
  case "$1" in
    --output) out="$2"; shift 2 ;;
    --asset-catalog) cat_dir="$2"; shift 2 ;;
    *) shift ;;
  esac
done
mkdir -p "$(dirname "$out")" "$cat_dir/nitro_image_demo.imageset"
printf 'js' > "$out"
printf '<svg/>' > "$cat_dir/nitro_image_demo.imageset/image.svg"
"#;
        fs::write(&bun, script).unwrap();
        crate::test_support::make_executable(&bun).unwrap();

        let opts = RunIosOptions {
            project_dir: proj,
            configuration: BuildConfiguration::Debug,
            device: DeviceSelector::Auto,
            port: 8081,
            scheme: None,
            binary: None,
            output: None,
            build_dir: None,
            dev_client_ipa: None,
            build_cache: xdev_core::model::BuildCachePolicy::Reuse,
            install: InstallPolicy::Install,
            bundler: BundlerPolicy::Start,
            rebundle: xdev_core::model::RebundlePolicy::Default,
            simulator: false,
            sim_os: None,
            sim_arch: None,
            skip_preflight: false,
            output_format: OutputFormat::Json,
        };
        let staged =
            prepare_nitro_runtime_resources(&opts, &wrapper, &bun, &EnvSnapshot::default())
                .unwrap();
        assert_eq!(staged, vec!["Resources/nitro_image_demo.png".to_owned()]);
        assert!(!wrapper.path().join("Resources/main.hbc").exists());
        assert!(wrapper.path().join("Assets/debug-bundle.js").is_file());
        assert!(
            wrapper
                .path()
                .join("Resources/nitro_image_demo.png")
                .is_file()
        );
    }

    #[test]
    fn mirrors_nitro_last_build_app_and_rejects_traversal() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(proj.join(".nitro")).unwrap();
        let src_app = dir.path().join("cached/NitroUI Example.app");
        fs::create_dir_all(&src_app).unwrap();
        fs::write(src_app.join("Info.plist"), "<plist/>").unwrap();
        fs::write(src_app.join("NitroUI Example"), b"bin").unwrap();

        mirror_nitro_last_build_app(&proj, "src/index.tsx", "NitroUI Example", &src_app).unwrap();
        let mirrored =
            proj.join(".nitro/ios/Build/Products/Debug-iphonesimulator/NitroUI Example.app");
        assert!(mirrored.join("Info.plist").is_file());
        assert_eq!(fs::read(mirrored.join("NitroUI Example")).unwrap(), b"bin");

        // traversal/unsafe scheme rejected
        let err =
            mirror_nitro_last_build_app(&proj, "src/index.tsx", "../Escape", &src_app).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidManifest);

        // missing .nitro directory is a clean no-op
        let bare = dir.path().join("bare");
        fs::create_dir_all(&bare).unwrap();
        mirror_nitro_last_build_app(&bare, "src/index.tsx", "Demo", &src_app).unwrap();
        assert!(!bare.join(".nitro").exists());
    }

    #[test]
    fn forwards_all_nitro_app_local_products_and_deduplicates_packages() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("proj");
        for pkg in [
            "nitro-ui-runtime",
            "nitro-ui-dev",
            "app-t3platform",
            "app-t3uikit",
        ] {
            let p = proj.join(".nitro/native").join(pkg);
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("Package.swift"), "// stub").unwrap();
        }
        let app_dir = proj.join(".nitro/app");
        fs::create_dir_all(&app_dir).unwrap();
        let manifest = r#"
let package = Package(
  name: "NitroUIApp",
  dependencies: [
    .package(path: "../native/nitro-ui-runtime"),
    .package(path: "../native/nitro-ui-dev"),
    .package(path: "../native/app-t3platform"),
    .package(path: "../native/app-t3uikit")
  ],
  targets: [
    .target(
      name: "NitroUIApp",
      dependencies: [
        .product(name: "NitroUIRuntime", package: "nitro-ui-runtime"),
        .product(name: "NitroUIDev", package: "nitro-ui-dev"),
        .product(name: "T3Platform", package: "app-t3platform"),
        .product(name: "T3PlatformExtra", package: "app-t3platform"),
        .product(name: "T3UIKit", package: "app-t3uikit")
      ]
    )
  ]
)
"#;
        fs::write(app_dir.join("Package.swift"), manifest).unwrap();
        let (_, products) = resolve_nitro_deps(&proj).unwrap();
        assert_eq!(products.len(), 5);
        let pkg_swift = render_nitro_ui_wrapper_package_with_products(
            "ReactNitro",
            "17.0",
            &app_dir,
            &products,
            &[],
        );
        assert_eq!(pkg_swift.matches("app-t3platform\"").count(), 3);
        assert!(pkg_swift.contains(".product(name: \"T3Platform\", package: \"app-t3platform\")"));
        assert!(
            pkg_swift.contains(".product(name: \"T3PlatformExtra\", package: \"app-t3platform\")")
        );
        assert!(pkg_swift.contains(".product(name: \"T3UIKit\", package: \"app-t3uikit\")"));
        assert!(pkg_swift.contains(".product(name: \"NitroUIDev\", package: \"nitro-ui-dev\")"));
    }

    const NESTED_PBX: &str = r#"// !$*UTF8*$!
{ objects = {
  APP = { isa = PBXNativeTarget; buildConfigurationList = ALIST; name = ReactNitro; productType = "com.apple.product-type.application"; };
  ALIST = { isa = XCConfigurationList; buildConfigurations = (ADBG); };
  ADBG = { isa = XCBuildConfiguration; buildSettings = {
    APP_DISPLAY_NAME = "T3Nitro Dev";
    APP_URL_SCHEME = "t3nitro-dev";
    INFOPLIST_FILE = "ReactNitro/Info.plist";
    IPHONEOS_DEPLOYMENT_TARGET = 17.0;
    PRODUCT_BUNDLE_IDENTIFIER = "com.t3tools.nitrotrial.dev";
    PRODUCT_NAME = "$(TARGET_NAME)";
  }; name = Debug; };
}; }"#;

    #[test]
    fn stages_nested_xcodeproj_info_plist_with_custom_build_settings() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(proj.join(".nitro/app")).unwrap();
        fs::write(proj.join(".nitro/app/Package.swift"), "// stub").unwrap();
        fs::create_dir_all(proj.join("ios/ReactNitro.xcodeproj")).unwrap();
        fs::create_dir_all(proj.join("ios/ReactNitro")).unwrap();
        fs::write(proj.join("ios/ReactNitro/AppDelegate.swift"), "// app\n").unwrap();
        fs::write(
            proj.join("ios/ReactNitro/SceneDelegate.swift"),
            "// scene\n",
        )
        .unwrap();
        fs::write(
            proj.join("ios/ReactNitro/Info.plist"),
            "<plist version=\"1.0\"><dict>\
<key>CFBundleDisplayName</key><string>$(APP_DISPLAY_NAME)</string>\
<key>CFBundleURLSchemes</key><array><string>$(APP_URL_SCHEME)</string></array>\
<key>UISceneDelegateClassName</key><string>$(PRODUCT_MODULE_NAME).SceneDelegate</string>\
</dict></plist>",
        )
        .unwrap();
        fs::write(
            proj.join("ios/ReactNitro.xcodeproj/project.pbxproj"),
            NESTED_PBX,
        )
        .unwrap();
        let cfg = NitroUiAppConfig {
            name: "T3Nitro".to_owned(),
            entry: "src/index.tsx".to_owned(),
            layout_engine: None,
            ios: NitroUiIosConfig {
                project: "ios/ReactNitro.xcodeproj".to_owned(),
                scheme: "ReactNitro".to_owned(),
                target: None,
            },
        };
        let xcode = resolve_nitro_xcode_metadata(
            &proj.join("ios/ReactNitro.xcodeproj"),
            &cfg,
            BuildConfiguration::Debug,
        )
        .unwrap();
        let wrapper = SafeOutputRoot::open_or_create(&dir.path().join("out")).unwrap();
        stage_nitro_wrapper_package(
            &wrapper,
            &proj,
            &xcode,
            LinuxBuildTarget::DeviceArm64,
            8081,
            &[],
        )
        .unwrap();

        let plist_txt = fs::read_to_string(wrapper.path().join("Info.plist")).unwrap();
        assert!(plist_txt.contains("<string>T3Nitro Dev</string>"));
        assert!(plist_txt.contains("<string>t3nitro-dev</string>"));
        assert!(plist_txt.contains("<string>ReactNitro.SceneDelegate</string>"));
        let xtool_yml = fs::read_to_string(wrapper.path().join("xtool.yml")).unwrap();
        assert!(xtool_yml.contains("infoPath: \"Info.plist\""));
        assert!(
            wrapper
                .path()
                .join("Sources/ReactNitro/SceneDelegate.swift")
                .is_file()
        );
    }
}
