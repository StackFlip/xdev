//! Stage 3 first-class NitroUI Linux build and install engine.
//!
//! Verified against `margelo/nitro-ui` (`packages/nitro-ui-cli/src/{prepare,appConfig,appPackage,buildIOS}.ts`):
//! `nitro-ui prepare` already runs natively on Linux (`process.platform !== 'win32'`) and emits
//! `.nitro/native/*` + `.nitro/app/Package.swift` (Swift 6.4, C++20, zero CocoaPods).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::fingerprint::{
    CachedBuildEntry, FingerprintContext, NativeBuildCache, compute_native_fingerprint,
};
use xdev_core::macho::RpathAuditReport;
use xdev_core::model::{
    BuildConfiguration, BundlerPolicy, DeviceSelector, InstallPolicy, ProjectKind, RunIosOptions,
};
use xdev_core::overlay::{SafeOutputRoot, render_xtool_yml};
use xdev_core::pbxproj::read_pbxproj;
use xdev_core::plist_util::prepare_ios_info_plist;
use xdev_core::storyboard::compile_launch_storyboard_to_dir;

use crate::build_common::{
    BeforeLaunchHook, LinuxBuildTarget, SimInstallTarget, SimLaunchOutcome, cache_app_path,
    cache_matches_target, can_reuse_native_build_cache, configured_subdir, copy_app_bundle_to,
    install_and_launch_app_with_hook, install_and_launch_on_simulator, lock_build,
    prepare_simulator_app_bundle, prepend_swift_path, require_bundle, reset_generated,
    resolve_build_root, resolve_default_packager_host, resolve_linux_build_target, run_checked_cmd,
    run_xtool_build_for_triple, run_xtool_dev_run, verify_rpath_for_target,
};
use crate::toolchain::{EnvSnapshot, ToolchainProbe, find_executable_in_env, resolve_js_runtime};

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
    let mut pkg_deps = vec![format!(
        "        .package(path: {:?}),",
        nitro_app_pkg_path.to_string_lossy()
    )];
    let mut target_deps =
        vec!["                .product(name: \"NitroUIApp\", package: \"app\"),".to_owned()];

    if let Some(rt_path) = nitro_runtime_pkg_path {
        pkg_deps.push(format!(
            "        .package(path: {:?}),",
            rt_path.to_string_lossy()
        ));
        target_deps.push(
            "                .product(name: \"NitroUIRuntime\", package: \"nitro-ui-runtime\"),"
                .to_owned(),
        );
    }
    if let Some(dev_path) = nitro_dev_pkg_path {
        pkg_deps.push(format!(
            "        .package(path: {:?}),",
            dev_path.to_string_lossy()
        ));
        target_deps.push(
            "                .product(name: \"NitroUIDev\", package: \"nitro-ui-dev\"),".to_owned(),
        );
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
    app_name: String,
    ios_scheme: String,
    entry: String,
    bundle_id: String,
    deployment_target: String,
    info_plist_rel: Option<String>,
    wrapper_dir: PathBuf,
    build_dir: PathBuf,
    cache_path: PathBuf,
    cache: NativeBuildCache,
    target: LinuxBuildTarget,
    sim_install: Option<SimInstallTarget>,
    fingerprint: String,
    swift_path: String,
    should_install: bool,
    dev_server_url: Option<String>,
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
    run_nitro_prepare(&bun_bin, &options.project_dir)?;
    let xcodeproj_path = options.project_dir.join(&app_cfg.ios.project);
    let (app_name, bundle_id, deployment_target, info_plist_rel) =
        resolve_nitro_xcode_metadata(&xcodeproj_path, &app_cfg, options.configuration)?;
    let should_install = options.install == InstallPolicy::Install
        && options.device != DeviceSelector::GenericBuildOnly;
    let (target, sim_install) = resolve_linux_build_target(options, should_install, env)?;
    let root = SafeOutputRoot::open_or_create(&resolve_build_root(&options.project_dir, env))?;
    let build_dir = root.path().to_path_buf();
    let wrapper_dir = build_dir.join(configured_subdir(
        nitro_wrapper_subdir(target),
        options.configuration,
    ));
    let cache_path = build_dir.join("fingerprint-cache.json");
    let packager_host = resolve_default_packager_host(options.configuration, options.bundler, env);
    let fingerprint =
        compute_nitro_fingerprint(options, probe, &app_cfg, target, packager_host.clone())?;
    let cache = NativeBuildCache::load_or_empty(&cache_path)?;
    Ok(NitroBuildSession {
        bun_bin,
        xtool_bin,
        app_name,
        ios_scheme: app_cfg.ios.scheme,
        entry: app_cfg.entry,
        bundle_id,
        deployment_target,
        info_plist_rel,
        wrapper_dir,
        build_dir,
        cache_path,
        cache,
        target,
        sim_install,
        fingerprint,
        swift_path: prepare_nitro_swift_path(
            &root,
            swift_bin,
            probe.swift_cpp_include.as_deref(),
            &env.path,
        )?,
        should_install,
        dev_server_url: nitro_dev_server_url(options, packager_host.as_deref()),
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
    let _lock = lock_build(&SafeOutputRoot::open_or_create(&resolve_build_root(
        &options.project_dir,
        env,
    ))?)?;
    let mut session = prepare_nitro_build_session(options, probe, env)?;
    let need_signed_cache = session.should_install && !session.target.is_simulator();
    let report = if can_reuse_native_build_cache(options)
        && let Some(hit) = session
            .cache
            .lookup_valid_for(&session.fingerprint, need_signed_cache)
        && cache_matches_target(hit, &session.build_dir, session.target)
        && (session.target.is_simulator() || !hit.app_bundle_path.join("main.hbc").exists())
    {
        reuse_cached_nitro_build(
            options,
            hit,
            session.target,
            session.sim_install.as_ref(),
            session.xtool_bin,
            &session.swift_path,
            session.dev_server_url.as_deref(),
            session.should_install,
            before_launch,
        )?
    } else {
        build_fresh_nitro_ui(options, &mut session, env, before_launch)?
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
    Ok(report)
}

fn resolve_nitro_derived_base(project_dir: &Path, entry: &str) -> PathBuf {
    let rel = Path::new(entry);
    if rel.is_absolute()
        || rel
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    {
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
) -> Result<NitroUiBuildReport, XdevError> {
    let wrapper_root = SafeOutputRoot::open_or_create(&session.wrapper_dir)?;
    let resource_entries =
        prepare_nitro_runtime_resources(options, &wrapper_root, &session.bun_bin, env)?;
    stage_nitro_wrapper_package(
        &wrapper_root,
        &options.project_dir,
        &session.app_name,
        &session.bundle_id,
        &session.deployment_target,
        session.target,
        session.info_plist_rel.as_deref(),
        options.port,
        &resource_entries,
    )?;

    let (app_bundle_path, rpath_audit, sim_out) = compile_and_install_nitro_app(
        options,
        &session.build_dir,
        &wrapper_root,
        &session.app_name,
        &session.bundle_id,
        session.target,
        session.sim_install.as_ref(),
        &session.fingerprint,
        session.xtool_bin,
        &session.swift_path,
        session.dev_server_url.as_deref(),
        session.should_install,
        before_launch,
    )?;
    record_nitro_cache(
        &mut session.cache,
        &session.cache_path,
        &session.fingerprint,
        &session.app_name,
        &session.bundle_id,
        &app_bundle_path,
        session.should_install || session.target.is_simulator(),
    )?;

    Ok(NitroUiBuildReport {
        app_name: session.app_name.clone(),
        bundle_identifier: session.bundle_id.clone(),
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

enum SvgRasterizer {
    ImageMagick(PathBuf),
    RsvgConvert(PathBuf),
    Inkscape(PathBuf),
}

fn find_svg_rasterizer(env: &EnvSnapshot) -> Option<SvgRasterizer> {
    if let Some(bin) =
        find_executable_in_env(env, "magick").or_else(|| find_executable_in_env(env, "convert"))
    {
        return Some(SvgRasterizer::ImageMagick(bin));
    }
    if let Some(bin) = find_executable_in_env(env, "rsvg-convert") {
        return Some(SvgRasterizer::RsvgConvert(bin));
    }
    find_executable_in_env(env, "inkscape").map(SvgRasterizer::Inkscape)
}

fn find_jpeg_converter(env: &EnvSnapshot) -> Option<PathBuf> {
    find_executable_in_env(env, "magick").or_else(|| find_executable_in_env(env, "convert"))
}

fn rasterize_svg_to_png(tool: &SvgRasterizer, svg_path: &Path, dst_png: &Path, scale: u8) -> bool {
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
    let status = match tool {
        SvgRasterizer::ImageMagick(bin) => Command::new(bin)
            .arg("-background")
            .arg("none")
            .arg("-density")
            .arg(dpi)
            .arg(svg_path)
            .arg(dst_png)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
        SvgRasterizer::RsvgConvert(bin) => Command::new(bin)
            .arg("-z")
            .arg(zoom)
            .arg("-o")
            .arg(dst_png)
            .arg(svg_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
        SvgRasterizer::Inkscape(bin) => Command::new(bin)
            .arg(svg_path)
            .arg("--export-type=png")
            .arg(format!("--export-dpi={dpi}"))
            .arg(format!("--export-filename={}", dst_png.display()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    };
    let ok = status.is_ok_and(|s| s.success())
        && fs::symlink_metadata(dst_png).is_ok_and(|meta| meta.is_file() && meta.len() > 0);
    if !ok {
        drop(fs::remove_file(dst_png));
    }
    ok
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

fn stage_imageset_svg(
    res_root: &SafeOutputRoot,
    stem: &str,
    svg_path: &Path,
    rasterizer: Option<&SvgRasterizer>,
) -> Result<Vec<String>, XdevError> {
    let mut staged = Vec::new();
    if let Some(tool) = rasterizer {
        for (scale, dst_name) in [
            (1u8, format!("{stem}.png")),
            (2u8, format!("{stem}@2x.png")),
            (3u8, format!("{stem}@3x.png")),
        ] {
            let dst_path = res_root.assert_contained(Path::new(&dst_name))?;
            if rasterize_svg_to_png(tool, svg_path, &dst_path, scale) {
                staged.push(format!("Resources/{dst_name}"));
            }
        }
    }
    if staged.is_empty() {
        let fallback_name = format!("{stem}.png");
        res_root.write_if_changed(Path::new(&fallback_name), FALLBACK_TRANSPARENT_1X1_PNG)?;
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
            res_root.write_if_changed(Path::new(&dst_name), &bytes)?;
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
    let rasterizer = find_svg_rasterizer(env);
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
        if fs::symlink_metadata(&svg_path).is_ok_and(|meta| meta.is_file()) {
            staged.extend(stage_imageset_svg(
                &res_root,
                stem,
                &svg_path,
                rasterizer.as_ref(),
            )?);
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

#[expect(
    clippy::too_many_arguments,
    reason = "compiles, verifies Mach-O rpaths, installs, and stages fingerprinted .app"
)]
fn compile_and_install_nitro_app(
    options: &RunIosOptions,
    build_dir: &Path,
    wrapper_root: &SafeOutputRoot,
    app_name: &str,
    bundle_id: &str,
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    fingerprint: &str,
    xtool_bin: &Path,
    swift_path: &str,
    dev_server_url: Option<&str>,
    should_install: bool,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<(PathBuf, RpathAuditReport, SimLaunchOutcome), XdevError> {
    reset_generated(wrapper_root, "xtool")?;
    let triple_opt = target.is_simulator().then(|| target.triple());
    run_xtool_build_for_triple(
        xtool_bin,
        wrapper_root.path(),
        swift_path,
        options.configuration,
        triple_opt,
    )?;
    let built_app_path = wrapper_root
        .path()
        .join("xtool")
        .join(format!("{app_name}.app"));
    if dev_server_url.is_some() {
        strip_stale_nitro_hbc_in_app(&built_app_path)?;
    }
    if target.is_simulator() {
        prepare_simulator_app_bundle(&built_app_path, app_name, target, false)?;
    }
    let rpath_audit = verify_rpath_for_target(&built_app_path, app_name, target)?;
    let app_bundle_path = cache_app_path(build_dir, fingerprint, app_name)?;
    if target.is_simulator() {
        copy_app_bundle_to(&built_app_path, &app_bundle_path)?;
    }
    let sim_out = install_nitro_artifact(
        options,
        wrapper_root.path(),
        &built_app_path,
        &app_bundle_path,
        bundle_id,
        target,
        sim_install,
        xtool_bin,
        swift_path,
        dev_server_url,
        should_install,
        before_launch,
    )?;
    if !target.is_simulator() {
        copy_app_bundle_to(&built_app_path, &app_bundle_path)?;
    }
    if let Some(out_path) = &options.output {
        copy_app_bundle_to(&app_bundle_path, out_path)?;
    }
    Ok((app_bundle_path, rpath_audit, sim_out))
}

#[expect(
    clippy::too_many_arguments,
    reason = "routes fresh NitroUI app install across simctl and USB xtool"
)]
fn install_nitro_artifact(
    options: &RunIosOptions,
    wrapper_dir: &Path,
    built_app_path: &Path,
    app_bundle_path: &Path,
    bundle_id: &str,
    target: LinuxBuildTarget,
    sim_install: Option<&SimInstallTarget>,
    xtool_bin: &Path,
    swift_path: &str,
    dev_server_url: Option<&str>,
    should_install: bool,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<SimLaunchOutcome, XdevError> {
    if !should_install {
        return Ok(SimLaunchOutcome::default());
    }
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
    if let Some(url) = dev_server_url {
        install_and_launch_app_with_hook(
            xtool_bin,
            built_app_path,
            bundle_id,
            &options.device,
            swift_path,
            &["-NitroUIDevServerURL", url],
            before_launch,
        )?;
    } else {
        if let Some(hook) = before_launch {
            hook()?;
        }
        run_xtool_dev_run(
            xtool_bin,
            wrapper_dir,
            options.configuration,
            &options.device,
            swift_path,
        )?;
    }
    Ok(SimLaunchOutcome::default())
}

fn compute_nitro_fingerprint(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    app_cfg: &NitroUiAppConfig,
    target: LinuxBuildTarget,
    packager_host: Option<String>,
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
        xtool_version: probe.xtool_version.clone(),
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
    xtool_bin: &Path,
    swift_path: &str,
    dev_server_url: Option<&str>,
    should_install: bool,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<NitroUiBuildReport, XdevError> {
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
        if target.is_simulator() {
            let launch_args: Vec<String> = match dev_server_url {
                Some(url) => vec!["-NitroUIDevServerURL".to_owned(), url.to_owned()],
                None => Vec::new(),
            };
            install_and_launch_on_simulator(
                sim_install,
                &hit.app_bundle_path,
                &hit.bundle_identifier,
                &launch_args,
                before_launch,
            )?
        } else {
            let launch_args: Vec<&str> = match dev_server_url {
                Some(url) => vec!["-NitroUIDevServerURL", url],
                None => Vec::new(),
            };
            install_and_launch_app_with_hook(
                xtool_bin,
                &hit.app_bundle_path,
                &hit.bundle_identifier,
                &options.device,
                swift_path,
                &launch_args,
                before_launch,
            )?;
            SimLaunchOutcome::default()
        }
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

fn record_nitro_cache(
    cache: &mut NativeBuildCache,
    cache_path: &Path,
    fingerprint: &str,
    app_name: &str,
    bundle_id: &str,
    app_bundle_path: &Path,
    signed: bool,
) -> Result<(), XdevError> {
    cache.entries.insert(
        fingerprint.to_owned(),
        CachedBuildEntry {
            fingerprint: fingerprint.to_owned(),
            app_name: app_name.to_owned(),
            bundle_identifier: bundle_id.to_owned(),
            app_bundle_path: app_bundle_path.to_path_buf(),
            signed,
        },
    );
    cache.save_atomic(cache_path)
}

fn run_nitro_prepare(bun_bin: &Path, project_dir: &Path) -> Result<(), XdevError> {
    run_checked_cmd(bun_bin, &["run", "nitro-ui", "prepare"], project_dir, &[])
}

fn resolve_nitro_xcode_metadata(
    xcodeproj_path: &Path,
    cfg: &NitroUiAppConfig,
    configuration: BuildConfiguration,
) -> Result<(String, String, String, Option<String>), XdevError> {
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
    let deployment = settings
        .and_then(|c| c.deployment_target.clone())
        .or_else(|| meta.project_deployment_target.clone())
        .unwrap_or_else(|| "16.0".to_owned());
    let info_plist = settings.and_then(|c| c.info_plist_file.clone());
    Ok((app_name, bundle_id, deployment, info_plist))
}

fn resolve_nitro_deps(
    project_dir: &Path,
) -> Result<(PathBuf, Option<PathBuf>, Option<PathBuf>), XdevError> {
    let nitro_app_pkg = project_dir.join(".nitro/app");
    if !nitro_app_pkg.join("Package.swift").is_file() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!(
                "missing generated NitroUI Swift package at {}",
                nitro_app_pkg.display()
            ),
        )
        .with_hint("run `bun run nitro-ui prepare` inside the NitroUI project first"));
    }
    let rt_pkg = project_dir.join(".nitro/native/nitro-ui-runtime");
    let dev_pkg = project_dir.join(".nitro/native/nitro-ui-dev");
    let rt_opt = rt_pkg.join("Package.swift").is_file().then_some(rt_pkg);
    let dev_opt = dev_pkg.join("Package.swift").is_file().then_some(dev_pkg);
    Ok((nitro_app_pkg, rt_opt, dev_opt))
}

#[expect(
    clippy::too_many_arguments,
    reason = "stages NitroUI Package.swift, AppDelegate.swift, Info.plist, and xtool.yml"
)]
fn stage_nitro_wrapper_package(
    build_root: &SafeOutputRoot,
    project_dir: &Path,
    app_name: &str,
    bundle_id: &str,
    deployment_target: &str,
    target: LinuxBuildTarget,
    info_plist_rel: Option<&str>,
    port: u16,
    resources: &[String],
) -> Result<(), XdevError> {
    let (nitro_app_pkg, rt_opt, dev_opt) = resolve_nitro_deps(project_dir)?;
    let linker_flags = nitro_wrapper_linker_flags(target);
    let pkg_swift = render_nitro_ui_wrapper_package_with_linker_flags(
        app_name,
        deployment_target,
        &nitro_app_pkg,
        rt_opt.as_deref(),
        dev_opt.as_deref(),
        &linker_flags,
    );
    build_root.write_if_changed(
        &build_root.path().join("Package.swift"),
        pkg_swift.as_bytes(),
    )?;
    stage_nitro_app_delegate(
        build_root,
        project_dir,
        app_name,
        info_plist_rel,
        dev_opt.is_some(),
    )?;
    let info_path = stage_nitro_info_plist(
        build_root,
        project_dir,
        app_name,
        bundle_id,
        info_plist_rel,
        port,
    )?;
    let mut all_resources = resources.to_vec();
    all_resources.extend(stage_nitro_storyboards(
        build_root,
        project_dir,
        app_name,
        info_plist_rel,
    )?);

    let yml = render_xtool_yml(bundle_id, info_path, None, &all_resources);
    build_root.write_if_changed(&build_root.path().join("xtool.yml"), yml.as_bytes())?;
    Ok(())
}

fn nitro_wrapper_linker_flags(target: LinuxBuildTarget) -> Vec<String> {
    let mut flags = vec!["-Xlinker".to_owned(), "-ObjC".to_owned()];
    if target.is_simulator() {
        flags.push("-Xlinker".to_owned());
        flags.push("-adhoc_codesign".to_owned());
    }
    flags
}

pub(crate) fn shell_single_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

fn prepare_nitro_swift_path(
    build_root: &SafeOutputRoot,
    swift_bin: &Path,
    swift_cpp_include: Option<&Path>,
    existing_path: &str,
) -> Result<String, XdevError> {
    let base_path = prepend_swift_path(swift_bin, existing_path);
    let Some(include_dir) = swift_cpp_include else {
        return Ok(base_path);
    };
    let shims_parent = build_root.open_subdir(Path::new("shims"))?;
    let shim_root = shims_parent.open_subdir(Path::new("nitro-ui"))?;
    let quoted_swift = shell_single_quote(&swift_bin.to_string_lossy());
    let quoted_base_path = shell_single_quote(&base_path);
    let inc_flag = shell_single_quote(&format!("-I{}", include_dir.display()));
    let injected = format!("-Xcc {inc_flag} -Xcxx {inc_flag} -Xswiftc -Xcc -Xswiftc {inc_flag}");
    let swift_shim = format!(
        "#!/bin/sh\nexport PATH={quoted_base_path}\nif [ \"${{1:-}}\" = \"build\" ]; then\n  shift\n  exec {quoted_swift} build {injected} \"$@\"\nfi\nexec {quoted_swift} \"$@\"\n"
    );
    let swift_build_shim = format!(
        "#!/bin/sh\nexport PATH={quoted_base_path}\nexec {quoted_swift} build {injected} \"$@\"\n"
    );
    write_executable_shim(&shim_root, "swift", &swift_shim)?;
    write_executable_shim(&shim_root, "swift-build", &swift_build_shim)?;
    Ok(format!("{}:{base_path}", shim_root.path().display()))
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
        build_root.write_if_changed(&dst, &bytes)?;
    }
    Ok(())
}

fn find_nitro_ios_source_dir(
    project_dir: &Path,
    app_name: &str,
    info_plist_rel: Option<&str>,
) -> Option<PathBuf> {
    let mut candidates = vec![
        project_dir
            .join("ios")
            .join(app_name)
            .join("AppDelegate.swift"),
        project_dir.join("node_modules/nitro-ui-cli/ios/NitroUI/AppDelegate.swift"),
        project_dir.join("../../packages/nitro-ui-cli/ios/NitroUI/AppDelegate.swift"),
    ];
    if let Some(info_rel) = info_plist_rel
        && let Some(parent) = Path::new(info_rel).parent()
        && !parent.as_os_str().is_empty()
    {
        candidates.insert(0, project_dir.join(parent).join("AppDelegate.swift"));
    }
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
    app_name: &str,
    info_plist_rel: Option<&str>,
) -> Result<Vec<String>, XdevError> {
    let Some(source_dir) = find_nitro_ios_source_dir(project_dir, app_name, info_plist_rel) else {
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
    app_name: &str,
    info_plist_rel: Option<&str>,
    has_dev_pkg: bool,
) -> Result<(), XdevError> {
    reset_generated(build_root, "Sources")?;
    if let Some(source_dir) = find_nitro_ios_source_dir(project_dir, app_name, info_plist_rel) {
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
    build_root.write_if_changed(&dst, bytes)?;
    Ok(())
}

fn stage_nitro_info_plist(
    build_root: &SafeOutputRoot,
    project_dir: &Path,
    app_name: &str,
    bundle_id: &str,
    info_plist_rel: Option<&str>,
    port: u16,
) -> Result<Option<&'static str>, XdevError> {
    let Some(rel) = info_plist_rel else {
        return Ok(None);
    };
    let src = project_dir.join(rel);
    if !src.is_file() {
        return Ok(None);
    }
    let raw = fs::read(&src).map_err(|err| XdevError::io(&src, &err))?;
    let vars = BTreeMap::from([
        ("DEVELOPMENT_LANGUAGE".to_owned(), "en".to_owned()),
        ("EXECUTABLE_NAME".to_owned(), app_name.to_owned()),
        (
            "PRODUCT_MODULE_NAME".to_owned(),
            swift_module_name(app_name),
        ),
        ("PRODUCT_BUNDLE_IDENTIFIER".to_owned(), bundle_id.to_owned()),
        ("PRODUCT_NAME".to_owned(), app_name.to_owned()),
        ("PRODUCT_BUNDLE_PACKAGE_TYPE".to_owned(), "APPL".to_owned()),
        ("RCT_METRO_PORT".to_owned(), port.to_string()),
    ]);
    let expanded = prepare_ios_info_plist(&raw, &vars, &[1, 2])?;
    build_root.write_if_changed(&build_root.path().join("Info.plist"), &expanded)?;
    Ok(Some("Info.plist"))
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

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
        stage_nitro_wrapper_package(
            &wrapper,
            &proj,
            "MyNitroApp",
            "dev.stackflip.nitro",
            "16.0",
            LinuxBuildTarget::DeviceArm64,
            None,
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
            dev_client_ipa: None,
            build_cache: xdev_core::model::BuildCachePolicy::Reuse,
            install: InstallPolicy::Install,
            bundler: BundlerPolicy::Start,
            rebundle: xdev_core::model::RebundlePolicy::Default,
            simulator: true,
            sim_os: None,
            sim_arch: None,
            output_format: xdev_core::model::OutputFormat::Json,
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
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&mock_swift, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let no_inc = prepare_nitro_swift_path(&root, &mock_swift, None, "/usr/bin").unwrap();
        assert_eq!(no_inc, format!("{}:/usr/bin", bin_dir.display()));
        assert!(!root.path().join("shims/nitro-ui/swift").exists());

        let with_inc =
            prepare_nitro_swift_path(&root, &mock_swift, Some(&inc_dir), "/usr/bin").unwrap();
        let shim_dir = root.path().join("shims/nitro-ui");
        assert!(with_inc.starts_with(&format!("{}:", shim_dir.display())));
        let shim = shim_dir.join("swift");
        let build_shim = shim_dir.join("swift-build");
        assert!(shim.is_file() && build_shim.is_file());

        #[cfg(unix)]
        {
            use std::process::Command;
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

    #[test]
    fn stages_nitro_sibling_swift_files_and_sanitizes_module_name() {
        assert_eq!(swift_module_name("NitroUI Example"), "NitroUI_Example");
        assert_eq!(swift_module_name("NitroUIExample"), "NitroUIExample");
        assert_eq!(swift_module_name("123App"), "_123App");
        assert_eq!(swift_module_name(""), "App");
        assert_eq!(
            nitro_wrapper_linker_flags(LinuxBuildTarget::DeviceArm64),
            vec!["-Xlinker".to_owned(), "-ObjC".to_owned()]
        );
        assert_eq!(
            nitro_wrapper_linker_flags(LinuxBuildTarget::SimulatorX86_64),
            vec![
                "-Xlinker".to_owned(),
                "-ObjC".to_owned(),
                "-Xlinker".to_owned(),
                "-adhoc_codesign".to_owned()
            ]
        );

        let dir = TempDir::new().unwrap();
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

        stage_nitro_wrapper_package(
            &wrapper,
            &proj,
            "NitroUI Example",
            "com.example.NitroUI",
            "16.0",
            LinuxBuildTarget::DeviceArm64,
            Some("NitroUI Example/Info.plist"),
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
        use std::os::unix::fs::PermissionsExt as _;
        let dir = TempDir::new().unwrap();
        let wrapper = SafeOutputRoot::open_or_create(&dir.path().join("wrapper")).unwrap();
        let bun = dir.path().join("bun");
        let args_log = dir.path().join("bun.args");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nout=''\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = \"--output\" ]; then out=\"$2\"; shift 2; continue; fi\n  shift\ndone\nmkdir -p \"$(dirname \"$out\")\"\nprintf 'hbc' > \"$out\"\n",
            shell_single_quote(&args_log.to_string_lossy())
        );
        fs::write(&bun, script).unwrap();
        fs::set_permissions(&bun, fs::Permissions::from_mode(0o755)).unwrap();

        let mut opts = RunIosOptions {
            project_dir: dir.path().to_path_buf(),
            configuration: BuildConfiguration::Debug,
            device: DeviceSelector::Auto,
            port: 8081,
            scheme: None,
            binary: None,
            output: None,
            dev_client_ipa: None,
            build_cache: xdev_core::model::BuildCachePolicy::Reuse,
            install: InstallPolicy::Install,
            bundler: BundlerPolicy::Skip,
            rebundle: xdev_core::model::RebundlePolicy::Default,
            simulator: false,
            sim_os: None,
            sim_arch: None,
            output_format: xdev_core::model::OutputFormat::Json,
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
        stage_nitro_wrapper_package(
            &wrapper,
            &proj,
            "NitroUI Example",
            "com.example.NitroUI",
            "16.0",
            LinuxBuildTarget::DeviceArm64,
            Some("NitroUI Example/Info.plist"),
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
        use std::os::unix::fs::PermissionsExt as _;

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
        fs::set_permissions(&convert, fs::Permissions::from_mode(0o755)).unwrap();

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
        use std::os::unix::fs::PermissionsExt as _;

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
        fs::set_permissions(&bun, fs::Permissions::from_mode(0o755)).unwrap();

        let opts = RunIosOptions {
            project_dir: proj,
            configuration: BuildConfiguration::Debug,
            device: DeviceSelector::Auto,
            port: 8081,
            scheme: None,
            binary: None,
            output: None,
            dev_client_ipa: None,
            build_cache: xdev_core::model::BuildCachePolicy::Reuse,
            install: InstallPolicy::Install,
            bundler: BundlerPolicy::Start,
            rebundle: xdev_core::model::RebundlePolicy::Default,
            simulator: false,
            sim_os: None,
            sim_arch: None,
            output_format: xdev_core::model::OutputFormat::Json,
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
}
