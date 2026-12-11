//! Stage 3 first-class NitroUI Linux build and install engine.
//!
//! Verified against `margelo/nitro-ui` (`packages/nitro-ui-cli/src/{prepare,appConfig,appPackage,buildIOS}.ts`):
//! `nitro-ui prepare` already runs natively on Linux (`process.platform !== 'win32'`) and emits
//! `.nitro/native/*` + `.nitro/app/Package.swift` (Swift 6.4, C++20, zero CocoaPods).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::fingerprint::{
    CachedBuildEntry, FingerprintContext, NativeBuildCache, compute_native_fingerprint,
    fingerprint_app_dir,
};
use xdev_core::macho::{RpathAuditReport, verify_app_rpath_dependencies};
use xdev_core::model::{
    BuildConfiguration, BundlerPolicy, DeviceSelector, InstallPolicy, ProjectKind, RunIosOptions,
};
use xdev_core::overlay::{SafeOutputRoot, render_xtool_yml};
use xdev_core::pbxproj::read_pbxproj;
use xdev_core::plist_util::prepare_ios_info_plist;

use crate::build_common::{
    BeforeLaunchHook, can_reuse_native_build_cache, copy_app_bundle_to,
    install_and_launch_app_with_hook, prepend_swift_path, resolve_build_root,
    resolve_default_packager_host, run_checked_cmd, run_xtool_build, run_xtool_build_signed,
    run_xtool_dev_run,
};
use crate::toolchain::{EnvSnapshot, ToolchainProbe, resolve_js_runtime};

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
    /// Whether the app was signed and installed over USB.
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
            swiftSettings: [.interoperabilityMode(.Cxx)]\n\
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
    bundle_id: String,
    deployment_target: String,
    info_plist_rel: Option<String>,
    wrapper_dir: PathBuf,
    build_dir: PathBuf,
    cache_path: PathBuf,
    cache: NativeBuildCache,
    fingerprint: String,
    swift_path: String,
    should_install: bool,
    dev_server_url: Option<String>,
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
        resolve_nitro_xcode_metadata(&xcodeproj_path, &app_cfg)?;
    let build_dir = resolve_build_root(&options.project_dir, env);
    let wrapper_dir = build_dir.join("nitro-ui");
    let cache_path = build_dir.join("fingerprint-cache.json");
    let packager_host = resolve_default_packager_host(options.configuration, options.bundler, env);
    let fingerprint = compute_nitro_fingerprint(options, probe, &app_cfg, packager_host.clone())?;
    let cache = NativeBuildCache::load_or_empty(&cache_path)?;
    Ok(NitroBuildSession {
        bun_bin,
        xtool_bin,
        app_name,
        bundle_id,
        deployment_target,
        info_plist_rel,
        wrapper_dir,
        build_dir,
        cache_path,
        cache,
        fingerprint,
        swift_path: prepend_swift_path(swift_bin, &env.path),
        should_install: options.install == InstallPolicy::Install
            && options.device != DeviceSelector::GenericBuildOnly,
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
    let mut session = prepare_nitro_build_session(options, probe, env)?;
    if can_reuse_native_build_cache(options)
        && let Some(hit) = session
            .cache
            .lookup_valid_for(&session.fingerprint, session.should_install)
    {
        return reuse_cached_nitro_build(
            options,
            hit,
            session.xtool_bin,
            &session.swift_path,
            session.dev_server_url.as_deref(),
            session.should_install,
            before_launch,
        );
    }

    let wrapper_root = SafeOutputRoot::open_or_create(&session.wrapper_dir)?;
    let resource_entries =
        prepare_nitro_runtime_resources(options, &wrapper_root, &session.bun_bin)?;
    stage_nitro_wrapper_package(
        &wrapper_root,
        &options.project_dir,
        &session.app_name,
        &session.bundle_id,
        &session.deployment_target,
        session.info_plist_rel.as_deref(),
        options.port,
        &resource_entries,
    )?;

    let (app_bundle_path, rpath_audit) = compile_and_install_nitro_app(
        options,
        &session.build_dir,
        &wrapper_root,
        &session.app_name,
        &session.bundle_id,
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
        session.should_install,
    )?;

    Ok(NitroUiBuildReport {
        app_name: session.app_name,
        bundle_identifier: session.bundle_id,
        app_bundle_path,
        fingerprint: session.fingerprint,
        cache_hit: false,
        rpath_audit,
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

fn prepare_nitro_runtime_resources(
    options: &RunIosOptions,
    wrapper_root: &SafeOutputRoot,
    bun_bin: &Path,
) -> Result<Vec<String>, XdevError> {
    if options.configuration != BuildConfiguration::Release
        && options.bundler != BundlerPolicy::Skip
    {
        return Ok(Vec::new());
    }
    let res_root = wrapper_root.open_subdir(Path::new("Resources"))?;
    let bundle_out = res_root.assert_contained(Path::new("main.hbc"))?;
    let out_str = bundle_out.to_string_lossy().into_owned();
    let mut args = vec![
        "run",
        "nitro-ui",
        "bundle",
        "--platform",
        "ios",
        "--output",
        &out_str,
    ];
    if options.configuration == BuildConfiguration::Release {
        args.push("--release");
    }
    run_checked_cmd(bun_bin, &args, &options.project_dir, &[])?;
    Ok(vec!["Resources/main.hbc".to_owned()])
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
    fingerprint: &str,
    xtool_bin: &Path,
    swift_path: &str,
    dev_server_url: Option<&str>,
    should_install: bool,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<(PathBuf, RpathAuditReport), XdevError> {
    run_xtool_build(
        xtool_bin,
        wrapper_root.path(),
        swift_path,
        options.configuration,
    )?;
    let built_app_path = wrapper_root
        .path()
        .join("xtool")
        .join(format!("{app_name}.app"));
    let rpath_audit = verify_nitro_rpath(&built_app_path, app_name)?;

    if should_install {
        if let Some(url) = dev_server_url {
            run_xtool_build_signed(
                xtool_bin,
                wrapper_root.path(),
                swift_path,
                options.configuration,
            )?;
            install_and_launch_app_with_hook(
                xtool_bin,
                &built_app_path,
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
                wrapper_root.path(),
                options.configuration,
                &options.device,
                swift_path,
            )?;
        }
    }

    let app_bundle_path =
        fingerprint_app_dir(build_dir, fingerprint).join(format!("{app_name}.app"));
    copy_app_bundle_to(&built_app_path, &app_bundle_path)?;
    if let Some(out_path) = &options.output {
        copy_app_bundle_to(&app_bundle_path, out_path)?;
    }
    Ok((app_bundle_path, rpath_audit))
}

fn compute_nitro_fingerprint(
    options: &RunIosOptions,
    probe: &ToolchainProbe,
    app_cfg: &NitroUiAppConfig,
    packager_host: Option<String>,
) -> Result<String, XdevError> {
    let fp_ctx = FingerprintContext {
        kind: ProjectKind::NitroUi,
        configuration: options.configuration,
        target_triple: None,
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

fn verify_nitro_rpath(
    app_bundle_path: &Path,
    app_name: &str,
) -> Result<RpathAuditReport, XdevError> {
    let audit = verify_app_rpath_dependencies(app_bundle_path, app_name)?;
    if !audit.missing_libraries.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "NitroUI Link Verification Gate failed: missing @rpath libraries: {}",
                audit.missing_libraries.join(", ")
            ),
        ));
    }
    Ok(audit)
}

fn reuse_cached_nitro_build(
    options: &RunIosOptions,
    hit: &CachedBuildEntry,
    xtool_bin: &Path,
    swift_path: &str,
    dev_server_url: Option<&str>,
    should_install: bool,
    before_launch: Option<BeforeLaunchHook<'_>>,
) -> Result<NitroUiBuildReport, XdevError> {
    let rpath_audit = verify_nitro_rpath(&hit.app_bundle_path, &hit.app_name)?;
    if let Some(out_path) = &options.output {
        copy_app_bundle_to(&hit.app_bundle_path, out_path)?;
    }
    if should_install {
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
    }
    Ok(NitroUiBuildReport {
        app_name: hit.app_name.clone(),
        bundle_identifier: hit.bundle_identifier.clone(),
        app_bundle_path: hit.app_bundle_path.clone(),
        fingerprint: hit.fingerprint.clone(),
        cache_hit: true,
        rpath_audit,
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
) -> Result<(String, String, String, Option<String>), XdevError> {
    let pbx_path = xcodeproj_path.join("project.pbxproj");
    let meta = read_pbxproj(&pbx_path)?;
    let chosen = cfg
        .ios
        .target
        .as_deref()
        .and_then(|req| meta.primary_ios_app_target(Some(req)))
        .or_else(|| meta.primary_ios_app_target(None));
    let app_name = chosen.map_or_else(|| cfg.name.clone(), |t| t.name.clone());
    let debug = chosen.and_then(|t| {
        t.configurations
            .get("Debug")
            .or_else(|| t.configurations.values().next())
    });
    let bundle_id = debug
        .and_then(|c| c.bundle_identifier.clone())
        .unwrap_or_else(|| format!("dev.stackflip.{}", cfg.name.to_ascii_lowercase()));
    let deployment = debug
        .and_then(|c| c.deployment_target.clone())
        .or_else(|| meta.project_deployment_target.clone())
        .unwrap_or_else(|| "16.0".to_owned());
    let info_plist = debug.and_then(|c| c.info_plist_file.clone());
    Ok((app_name, bundle_id, deployment, info_plist))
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
    info_plist_rel: Option<&str>,
    port: u16,
    resources: &[String],
) -> Result<(), XdevError> {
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
    let rt_opt = rt_pkg
        .join("Package.swift")
        .is_file()
        .then_some(rt_pkg.as_path());
    let dev_opt = dev_pkg
        .join("Package.swift")
        .is_file()
        .then_some(dev_pkg.as_path());

    let pkg_swift = render_nitro_ui_wrapper_package(
        app_name,
        deployment_target,
        &nitro_app_pkg,
        rt_opt,
        dev_opt,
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

    let yml = render_xtool_yml(bundle_id, info_path, None, resources);
    build_root.write_if_changed(&build_root.path().join("xtool.yml"), yml.as_bytes())?;
    Ok(())
}

fn stage_nitro_app_delegate(
    build_root: &SafeOutputRoot,
    project_dir: &Path,
    app_name: &str,
    info_plist_rel: Option<&str>,
    has_dev_pkg: bool,
) -> Result<(), XdevError> {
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

    let bytes = match candidates.into_iter().find(|p| p.is_file()) {
        Some(path) => fs::read(&path).map_err(|err| XdevError::io(&path, &err))?,
        None if has_dev_pkg => DEFAULT_NITRO_APP_DELEGATE_DEV.as_bytes().to_vec(),
        None => DEFAULT_NITRO_APP_DELEGATE_PROD.as_bytes().to_vec(),
    };
    let dst = build_root
        .path()
        .join("Sources")
        .join(app_name)
        .join("AppDelegate.swift");
    build_root.write_if_changed(&dst, &bytes)?;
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
        ("PRODUCT_MODULE_NAME".to_owned(), app_name.to_owned()),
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
}
